# ekza-rust-server

Realtime backend for [space.ekza.io](https://space.ekza.io): presence, movement,
chat and per-space room state over Socket.IO (axum + socketioxide).

[Командные мини-игры, узлы Socket.IO и хранилища](docs/arena.md)

## Trust model

| Concern | Rule |
|---|---|
| Identity | Wallet signature (`auth`) and separately consented Ekza account session (`ekza request`). Only authorized wallets can edit room programs. Guests can change blocks in the public Sandbox. |
| Rooms | Space IDs must be in `1..=Config.total_spaces`. The full service also accepts `<spaceId>/world/<1..3>` for separate island rosters and `1/academy/{chess,museum,math,piano}` for Academy visitors. |
| Edits | `room program update` requires the signer to be the **current NFT holder** of that space, an on-chain **editor** (only while `Space.owner` still equals the holder), or a `MODERATOR_WALLETS` entry. Resolved via RPC, cached `OWNERSHIP_CACHE_SECS`. |
| Concurrency | Client echoes the `serverRevision` it last saw; mismatch → `rejected: "stale_revision"` with the current state. |
| Durability | Every applied update is written to `DATA_DIR/rooms/<id>.json` (atomic rename) **before** broadcast. Survives restarts. |
| Content | Room state is schema-validated: ≤200 objects, known kinds, finite transforms, `linkUrl` must be `http(s)://`, `modelDataUrl` must be `https://` or `ipfs://` (inline `data:` refused). |
| Abuse | Per-socket token buckets (chat, move, edits, auth, joins), string caps, world bounds. |
| Origins | `CORS_ALLOWED_ORIGINS` is enforced on the Socket.IO handshake (403 for foreign `Origin`) and as REST CORS. No wildcard default. |

## Protocol (client → server)

| Event | Payload | Notes |
|---|---|---|
| `auth` | `{ pubkey, signature }` base58 | Sign the `message` from `auth nonce` with `signMessage`. |
| `join-space` | `"<spaceId>"` or `{ roomId, presenceToken?, claimId? }` | Object form atomically claims a presence. A monotonic `claimId` rejects stale navigation. All rooms get `existing clients` and `presence ready`. Only numeric rooms get `room program state` and `room access`. |
| `leave-space` | `"<spaceId>"` or `{ roomId, claimId? }` | A newer claim-aware leave also cancels an in-flight join. |
| `set user data` | `{ nickname, avatar, avatarHeightScale?, presenceToken? }` | ≤32 / ≤512 chars. Full Space sends a private per-tab token for reconnects. Guests may wear only bundled paths. Other choices and height overrides require a Hub session. |
| `move` | `{ position:[x,y,z], rotation, seq?, sentAt? }` | |
| `chat message` | `{ message }` or `"text"` | ≤500 chars |
| `request room program` | `{ roomId }` | Must have joined. |
| `room program update` | `{ roomId, state, serverRevision, writerVersion? }` | Auth + edit access required. |

Server → client: `auth nonce { nonce, message }`, `auth result { ok, wallet?, error? }`,
`room access { roomId, canEdit, holder?, isOpen, minted }`,
`presence superseded { roomId }` when a newer connection reclaims the same token in that room,
`presence ready { roomId, claimId? }` after the matching snapshot is committed,
`profile deferred` with a delay in milliseconds to retry the latest appearance if rate limited,
`room program state { roomId, state, serverRevision, serverTime, maxWriterVersion, sourceClientId?, rejected? }`,
`room error { roomId, code, detail? }` with codes
`invalid_room | chain_unavailable | auth_required | forbidden | stale_revision | invalid_state | rate_limited | storage_failed`,
plus `existing clients`, `new user`, `move`, `chat message`, `delete`. Presence
snapshots and `new user`/`move` payloads include `avatarHeightScale` when set.

## Portal Hall guide

The character pilot launches its full room server on `HOST=127.0.0.1` with
a temporary `EKZA_HALL_GUIDE_PORT` and `EKZA_HALL_GUIDE_KEY`. The bridge
is disabled by default and unavailable in guest mode. Only accepted room
`1` chat with `guide: {ticket, lang}` calls the loopback guide. The
one-use ticket stays out of the public chat. Never log it. The guide
receives the message, its server ID, language and ticket. The pilot stores
these conversations locally and handles the player's history.

The normal chat acknowledgement precedes inference. A successful answer is
a public `chat message` from server ID `ekza:kitten` with `replyTo` set
to the original message ID and an optional `action` identifier. Clients
must allowlist actions and distinguish the guide by ID, never by nickname.
Unavailable or busy guides send `guide unavailable {roomId, replyTo}` only
to the requester if still in the hall.

### Public guide

The full server can opt in with `EKZA_HALL_GUIDE_PUBLIC=1`, the loopback
`EKZA_HALL_GUIDE_PORT` and `EKZA_HALL_GUIDE_KEY_FILE`. The latter contains
the same random key as the private guide service. Both processes must share
a network namespace. The dedicated operator uses a different 64-character
lowercase hex secret in `EKZA_HALL_WORKER_KEY_FILE`. Without that file the
worker endpoint is disabled. Never put these keys in browser builds.

Only the origin `https://space.ekza.io` may POST JSON to
`/api/characters/guide/{ticket,history,forget}`. The server binds each
request to the hash of a random host-only secure HttpOnly cookie. The worker
uses HTTPS POST on `/api/characters/guide/worker` with its bearer header,
without browser origins or cookies. Only the server can call the private
`/reply` endpoint. The rest of the room server retains its own CORS policy.
Set `EKZA_HALL_GUIDE_PROXY_CORS=1` when the edge already handles
preflight and sets credentialed CORS headers. The guide still checks the
exact browser origin on each request.

### Ekza Compute device pilot

Enabling the public guide also enables the [owner console and agent](https://github.com/ekza-space/space/blob/main/docs/compute/connect.md).
Serve the console on an allowed Socket.IO origin and proxy its same-origin
`POST /api/v1/compute/owner` with the original Origin and bearer.
The browser proves ownership through Registry. Devices use separate
`/api/v1/compute/device` and `/api/v1/compute/worker` endpoints over HTTPS.
Do not log request bodies, authorization headers or pairing codes.

Keep `DATA_DIR/compute-devices.sqlite` private and persistent. Back it up with
the SQLite backup API or with the server stopped, including its WAL files.
It stores ownership, credential verifiers, grants, activity counters and account points.
Loss of this database also loses legacy retirement state. Remove the old
worker file setting when retiring the fallback deployment permanently.

The authenticated owner action `{"action":"list"}` returns `devices` and
`points` with integer fields `total` and `today` (UTC), even with no devices.
One point records one accepted non-null Guide result, including operator
probes. Local checks, GPU utilization, duplicate submissions and failed
attempts earn nothing. Points measure contributions only. They are not
proof of publication, tokens or a redeemable balance. The device API
only exposes that installation's own reply counter.

The same owner endpoint also supports three contribution actions. Account
identity always comes from the authenticated Registry session.

| Request | Response |
| --- | --- |
| `{"action":"history"}` | Private UTC calendar containing `through`, `since`, `undated` and `days` |
| `{"action":"ranking"}` | Your `listed` status, `username`, `rank`, participant count `participants` and up to 100 `entries` |
| `{"action":"setRanking","listed":true}` | Joins the ranking and returns the same view. Send `false` to leave |

History spans 30 UTC dates ending on `through` (today by default).
The ascending `days` array contains only dates with credits, each as
`{"date":"2027-01-02","points":2}`. To page backwards, send `before`
with the first date of the current window (`through` minus 29 days),
even on a sparse page. Stop when that date reaches or precedes `since`.
The cursor is an exclusive ISO calendar date (YYYY-MM-DD). Future dates,
malformed cursors and pages ending before `since` return 400.
`since` is the earliest tracked day, or today for an empty account.

Participation is private by default. Joining requires a positive total and
a Registry username matching `[a-zA-Z0-9][a-zA-Z0-9_.-]{2,30}`, otherwise
the server returns 403. The private view shows the eligible name or null.
Joining snapshots the verified username. A rename takes effect only after
leaving and opting in again. Leaving deletes the listing and retains all
credits. Each entry contains only `username`, `rank`, `total` and a viewer-
specific boolean `me`. Equal totals share a competition rank. The caller
receives their rank even outside the first 100, or null when unlisted.

On first upgrade to points, retained replies (including revoked and
expired devices) seed `owner_points`. Previously pruned records cannot be
recovered. The calendar upgrade copies the last recorded UTC bucket,
including a previous day's bucket, into `owner_point_days` exactly once.
`owner_point_history` records the first tracked date and the fixed
`undated` remainder. `owner_ranking` holds only opt-ins. These additions
retain SQLite schema version 1. Both counters update atomically from
the same positive device reply delta and survive device cleanup. For a
binary rollback, keep this database in place. Earlier v1 writers still
trigger both credits, even if they lack the newer read actions.

Only one installation may serve the public Guide. Inspect the machine and
verify the device ID and exact local model digest independently. Pairing,
a self-reported test and a matching display name do not establish trust.
Stop the prior worker before approving the new one. Run locally with the
same DATA_DIR and service configuration as the server.

```sh
server compute-review approve DEVICE_ID MODEL_DIGEST
server compute-review disable DEVICE_ID MODEL_DIGEST
```

Approval retires the legacy worker route even across restart, pause,
revocation and disable. Disable releases the slot for the next review.
Keep the private guide on loopback. If containers share the server's
network namespace, stop the guide first and start it last. Verify both
processes can reach the same loopback listener after every switch.

Run `cargo build --locked --bin server` and `node e2e/compute-connect.mjs`
for isolated enrollment, revocation and cutover checks.

## Demo planet studios

The full site uses twelve separate `1/planet/<1..12>` presence channels.
A planet number is a demo slot, independent of the numbered NFT spaces.
The `planet request` event accepts `{key, action}` with a browser-local
random 128-bit bearer key. Never include it in a link or log the request.
List and rent work from the gallery. Open, paint, furnish and release
require membership in the studio. Writes require the renter's key and
the exact room revision. Visitors receive a `planet changed` notice
and request the saved wall and layout. A studio fits 18 pieces.

The server pins approved models in `src/realtime/room-props.json`.
Free items work without an account or Registry. On saves with priced
pieces, both studio and regular room paths require active grants from
`POST /v1/account/space/props` for the same account, ID and file hash.
Apply Registry migration `202612250001_space_props.sql` before enabling
priced inventory. This endpoint only reads rights. It cannot take payment.

One active rental per browser key lasts one hour. Artwork is public to
visitors and limited to 256 strokes and 8,192 points. Studio records under
`DATA_DIR/planet-demos/` contain private keys, layouts and artwork.
Keep this directory private. Restarting the single server preserves leases.
Release or expiry clears the art, furniture and key. Expired records are swept once
per minute and checked on every request.

## Public Sandbox

Only visitors currently in `1/world/3` on the full service can use these
events. The reviewed guest endpoint has no Sandbox handlers.

* `sandbox sync` takes an acknowledgement callback and returns
  `{version: 1, revision, cells}`. Cells are changes from the Blank canvas
  seed, keyed by cell index. Zero denotes a hole.
* `sandbox edit` takes `{id, from, value}` and an acknowledgement callback.
  The expected material must match that cell. A successful commit returns
  `{revision, id, value}` and emits the same `sandbox block` delta to peers.
  On `{error: "conflict"}` or a revision gap, fetch a fresh snapshot.
* The public world has a protected landing strip, a limit of 2,048 changed
  cells and a per-socket budget of eight requests per second with a burst of 16.
  There is no public whole-map replacement or reset.

Include `DATA_DIR/sandboxes/1.json` in backups alongside `DATA_DIR/rooms/`.
A single server process serializes writes and atomically replaces this file
before acknowledging each edit. Unreadable saves block editing until repaired.
The registry's personal worlds remain separate.

## Editable levels

The initial snapshot and update broadcasts advertise `maxWriterVersion: 3`.
Send the full state at the last observed revision. The server requires
`stored.version <= state.version <= writerVersion`. An omitted writer version
means 1. A rejected downgrade returns the current snapshot with
`rejected: "invalid_state"`. Rooms stay at their existing version until an
editor adds a feature that requires a newer version.

Only v3 cubes can specify `physics`. Omit it for decorations. Use `solid` for
a fixed box or `spawn` for the single starting platform. Positions are in
world units within ±256, absolute dimensions range from 0.1 through 80,
and rotations are XYZ Euler angles in radians. The start must be flat,
at least 2 units wide and deep, centered within ±36 on X and Z, with
its top at or above −1.70. Keep clearance over the center for the largest
player shape. The [validator](src/realtime/validate.rs) checks the rotated
world bounds. The client simulates movement. These checks do not establish
authoritative positions or scores.

Roll out the server before clients. Test an upgrade on a copy of the room
data before allowing authoring. Once v3 rooms exist, keep a v3-capable
server during a frontend rollback. An older server may refuse these rooms.
Retain a backup by revision and reconcile newer edits before any restore.

## Isolated guest rehearsal

The default process uses `/socket.io` and the full protocol above. To run
a **separate** read-only process with a copy of reviewed room files, set
`EKZA_GUEST_ROOMS` to the same list as Core's `VITE_SPACE_GUEST_ROOMS`.
For example, `1@0,2@1` admits an empty home and revision 1 of room 2.
An empty, malformed or ambiguous list stops startup. The normal on-chain
room number check and the origin allowlist still apply.

This process uses only `/guest/socket.io` for Socket.IO. Only room entry,
exit, snapshot requests, built-in avatar selection and movement are active.
There is no wallet challenge, account session, chat, editor or Registry
refresh. All players appear as Guest. A room missing review or containing
anything beyond geometric primitives is refused before presence is confirmed.
Only hex RGB colors are accepted. Snapshot IDs and labels are regenerated,
optional links and file metadata are removed and `maxWriterVersion` is 0.

For a guest build, the server negotiates optional gzip files under
`/assets/` and `/avatars/defaults/` with `Accept-Encoding`. Keep the original
scripts, stylesheets and bundled GLBs alongside their matching `.gz` files. The original still works on its own.
Missing assets return 404. Invitation and room URLs keep their SPA fallback.

Use a dedicated guest static build, origin and data directory. The server
caches the first acceptable revision in memory. Replace the reviewed files
and restart the guest process when changing or withdrawing approved content.
Keep revision numbers unique across restores. The full site stays on its
own server. This mode restricts the available content and commands, and
does not authenticate individual testers.

## Run

```bash
cp .env.example .env        # edit
cargo run --bin server
```

`make server` uses `STATIC_DIR=build`. A missing web build is fine for a
standalone API server. Keep `DATA_DIR` (default `data`) on a private volume,
outside the public tree. Startup rejects equal or nested roots, including
aliases through symbolic links. Only place reviewed static files in the
public tree and keep links to private files out of it. Socket transport
logs are limited to warnings and errors even with `RUST_LOG=trace`.

### My Space

A permanent home belongs to one verified Ekza account. The public client opens
`/space/1#my-space`. Treat the random visit link as unlisted. It grants read
access and live presence, even while the owner is offline. Anyone can forward it.
It never grants editing rights. Keep links out of logs and analytics.

1. With an active Ekza session, send `home request` with `{"op":"mine"}`.
   The server resolves or creates one address and returns `{invite}`.
2. Join `1/home/<invite>` using the regular room claim and wait for `presence ready`.
   Guests can join existing homes without an account. Send `{op:"open",invite}`
   for the layout, strokes, owner flag and revision. The legacy editor adapter
   uses `room.id=1` and `until=0`. Neither field is a rental or an address.
3. Save a full furniture layout with `{op:"furnish",invite,revision,layout}`
   or a mural with `{op:"paint",invite,revision,strokes}`. Both advance one
   shared revision. Refresh on `conflict` or `home changed`. The server checks
   membership, Registry session, ownership, content bounds and prop access.
   A Registry outage blocks writes. Do not retry a stale edit automatically.

Keep `DATA_DIR/homes.sqlite` on a persistent private volume. Use a SQLite
online backup or stop the service before copying the directory with its WAL
files. Never replace current homes with an older backup during a code rollback.
One-hour planet rentals have separate storage.

For the isolated integration test, build the debug server with `cargo build
--locked --bin server`, install the existing test packages in `e2e/`, then run
`node e2e/my-space.mjs` from the repository root. The test starts its own
loopback Registry and checks two profiles, a visitor, concurrent edits and a restart.

Tests:

```bash
cargo test                  # unit: auth, chain decoding, validation, store, limits
cd e2e && yarn e2e:presence # guest-only duplicate-tab/reclaim smoke test
# e2e against a live cluster + a wallet that owns SPACE_ID:
cd e2e && yarn && SERVER_URL=http://127.0.0.1:3001 OWNER_KEYPAIR=~/owner.json SPACE_ID=3 node realtime.mjs
# then restart the server and:
PHASE=verify node realtime.mjs
```

## Deploy

`make deploy` (binary strategy) builds a static musl binary, uploads it and
restarts the container with `DATA_DIR` bind-mounted at `$(REMOTE_DATA_DIR)`
(default `$(DEPLOY_DIR)/data`) and log rotation. Override per environment:

```bash
make deploy DEPLOY_HOST=user@host \
  CORS_ALLOWED_ORIGINS=https://space.ekza.io \
  SOLANA_RPC_URL=https://<paid-rpc> \
  SPACE_PROGRAM_ID=2WtuXG6AX3erRp6eK5WiSTEEBec5zprQ7qLyLENfMQEH
```

Back up `$(REMOTE_DATA_DIR)` — it is the only copy of every space's layout.

## Known limits

- Single process, in-memory presence; horizontal scaling needs a shared adapter.
- WebSocket frame size is not capped below tungstenite's default (64 MiB); room
  payloads are validated after decode. Put the service behind a reverse proxy
  with connection limits.
- Movement is bounds-checked but not speed-checked (no anti-cheat).

## Ekza catalogue and account integration

Set `EKZA_REGISTRY_URL` to a trusted Registry base URL to enable the integration.
Empty disables it; HTTPS is required except loopback HTTP for isolated tests.
No browser-provided Registry URL is accepted. Requires Registry migration
`202609210002_space_sessions.sql` and its session endpoint/Studio consent screen.

`ekza request` takes one object with `op` and an acknowledgement callback. Replies
are `{ok:true,data}` or `{ok:false,status,error}`. Operations:

- `catalogue`: the complete free Studio catalogue approved for Space's VRM profile.
- `device` begins explicit Space sign-in consent in Ekza Hub. Email and password stay on Hub.
- `poll {deviceCode}`: only the device initiated by this socket.
- `session {token}`: Registry verifies the sign-in permission and account identity.
- `library`: requires a verified session, then reads only that account's Space library.
- `spaceTrail {operation}` calls Registry's `POST /v1/account/space/trails`.
  A guest can only open a published snapshot by its share ID. List, load,
  save, publish and unpublish require the current socket account and a
  valid Space session. Writes carry the last observed revision. On 409
  the client must read again before asking the player which draft to keep.
- `spaceWorld {operation}` uses the same session and revision protocol for
  Orbit Isles under `/v1/account/space/worlds`. Its room is a personal slot
  from 1 through 3. Apply Registry migration `202612220002_orbit_isles.sql`
  first. Shared room permissions and poses remain independent.
- `spaceWardrobe {operation}` loads or saves one private catalogue ID through
  Registry's `POST /v1/account/space/wardrobe` for the verified account.
  Apply `202612220003_space_wardrobe.sql` first. A saved ID grants no access.
- `equip {id,revisionId,sha256}` requires a Space session and validates against the server's catalogue and broadcasts
  the canonical `ekza-v2:<JSON rendition>` reference. Copied references cannot equip.
- `clear {avatar}` removes an approved appearance. Guests can select only a bundled path.
- `logout`: clears this socket's account and equipped avatar. Studio revokes the link itself.

`ekza revoked {kind:"account"|"avatar"}` tells the local client to clear its selection.
A 60-second refresh checks sessions with bounded concurrency and refreshes releases.
An unavailable/partial catalogue preserves active avatars; it never means an empty
list. An expired cache requires a successful read before a new equip. Socket edits
still use the existing wallet/chain checks. Tokens/account IDs never enter presence.

Apply Registry migration `202612220001_space_trails.sql` and deploy its
account route before enabling cloud saves. Preserve `EKZA_REGISTRY_URL`
and the persistent `DATA_DIR` mount across server replacements.

Build the server and run `node e2e/space-account.mjs` from this repository (requires
the sibling Core dependencies). It starts isolated local fixtures and verifies two
clients, reconnect, revocation and outage behavior over the actual Socket.IO layer.
See `../core/docs/space-account-migration.md` for the coordinated release sequence.

## Academy presence

The full server accepts `1/academy/chess`, `1/academy/museum`, `1/academy/math` and
`1/academy/piano` as separate Space 1 rosters. These rooms have no room
program or editor. Core uses its normal profile and presence events to
join, update avatars and leave. The lecture and piano share only presence.
Guest-only servers reject all four IDs.

In Core the chess namespace shares the main transport so the seat ID matches
the client's presence ID. The account session must use this same connection
for online play. Seat names are never used to look up avatars.
Run `node scripts/smoke-academy-presence.mjs` from the sibling Core checkout
after building the debug server.

## Tower Duel

The full server registers the public `/towers` Socket.IO namespace.
Guest-only deployments omit it. Core uses the existing transport so that
the pilot ID can be matched to the math room roster. At most 24 arenas
with two pilots each live in memory. Leaving or disconnecting removes
the pilot's arena. A server restart clears all matches.

For a friend match send `act` with `kind: "party"`, the pilot name and a
random 32-digit lowercase hexadecimal `key`. The first pilot waits up to
two minutes. The second pilot using the same key joins that arena. Only
participants see the arena in snapshots. A public join by number cannot
claim a seat. Keep the key in memory and deliver it through the accepted
game invitation. Treat it as a bearer credential. A match ends when a pilot
disconnects, and a new match needs a fresh key.

Clients receive an `arenas` snapshot with `rev` and `games` on connection
and after each change. Ignore snapshots with older revisions. Emit `act`
with `kind` set to `create` (name, level 1–3), `join` (name, id) or
`leave` (id). During a match send the arena id and zero-based turn with
`shoot` (route, b), `block` (t, z) or `next`. The server validates roles,
turns, puzzle solutions and the score. Both pilots confirm before the next
round. Invalid commands emit `reject`. There is no timer, ranking or
persistent state. Core's `scripts/smoke-towers.mjs` plays six rounds
against the debug server using the same puzzle module as the browser.

## Chess club

The full server registers `/chess` and guest-only deployments exclude it.
Allow viewing without an account. For seats and moves the server checks the
Ekza session on the same connection in the main namespace. Configure
`EKZA_REGISTRY_URL` for sign-in. A single account can hold only one seat.
The server uses the verified username. Account IDs stay out of public events.

A `club` snapshot contains a monotonically increasing revision, the table
limit and public positions. Send `act` with `kind: "sit"` and numeric `table`
(0 creates a table). For `kind: "move"` send the assigned table, current
half-move number `ply` and standard `uci` move string. Clients discard older
revisions. A rejected request gets a private `reject` code. Use `leave` or
`resign` with a table ID. A disconnect ends an active game. The last departure
removes the table. Use one process for the club, which hosts up to 24 games.

Keep `DATA_DIR/chess.sqlite3` on a persistent private volume. Use a SQLite
online backup or copy the closed database with its WAL files. The club saves
each move and commits the outcome and both Elo updates together. Ratings start
at 1200 with K=24. Games count after four half-moves, including resignations
and disconnects. On startup unfinished games become interrupted and unrated.
The archive lists finished games with at least one move. Its public fields
include names, date, moves, result and rating change. This database is
independent of anonymous usage metrics.

The `museum` event accepts these requests.

- `list` with numeric `before` (0 for newest) and boolean `mine` returns
  `archive` with up to 12 games and the top 50 ranked players. The personal
  filter requires the same account session as a seat.
- `record` with a positive `game` returns a public `record` including UCI moves.
- `create` with `game` and `ply` starts a screening. Negative game IDs select
  one of the five bundled Chess Pocket games. `join` takes the invitation
  `code`. Only the first member can `seek` with `code`, `ply` and `playing`.
  Each `screen` update contains the server position and member order. On
  `exit` or disconnect the next member takes over. The last departure
  discards the screening. Limits are 12 people per screening and 256 groups.

The standalone binary supports group screenings of bundled games and local
play on one device. Use the full service for online matches and the archive.

```sh
(cd ../core && node scripts/academy-preview.mjs dist/club/index.html --club)
cargo run --locked --bin chess_club -- 127.0.0.1 ../core/dist/club/index.html
```

Open `http://127.0.0.1:3001/` in two tabs. For two devices on a trusted LAN,
supply the host's private IPv4 address and open that exact address on both
devices. This HTTP demo serves the chosen file and the club alone. Use the
regular server with its HTTPS deployment for public testing.

## Optional anonymous usage metrics

Set `EKZA_PULSE_KEY_FILE` to an absolute path to a read-only file containing
32 random bytes encoded as 64 hex digits. Generate it with `openssl rand -hex 32`
and restrict the file to the server user. Keep it outside the static and data
directories. Omit the variable on guest servers and development environments
to disable Pulse routes. Rotate the key by replacing the file and restarting.

- `POST /api/v1/pulse/visit` accepts a JSON heartbeat from the hosted client.
  Only the production origin and the fixed device, language and world catalogs
  are accepted. Each request is at most 512 bytes. Counts are approximate
  browser telemetry. Never use them for billing, authorization or rewards.
- `POST /api/v1/pulse/landing` accepts a 32-character lowercase hex page
  code and one of `open`, `tour`, `classic`, `depart` from the two Ekza homepage
  origins. Only the first 30 minutes can be joined to visits. A restart loses
  unfinished joins. Space may send a day class, launch, ready time or startup
  failure. No persistent visitor code is collected. Cohorts use complete UTC
  days and remain null until an observation day is available.
- Authenticated guide workers may send `{"action":"gpuLoad","gpuPercent":42}`
  to the existing worker route. Enable `EKZA_HALL_GPU_INDEX=0` on a single
  NVIDIA worker to sample its whole device every five seconds. Missing samples
  are unknown. Latency histograms count successful replies. Queue occupancy
  comes from Education independently of device utilization.
- My Space events count committed writes and admitted visits, including
  reconnects. Existing homes contribute to the current read-only inventory
  only. No account or room identifier is added to the counters.
- `GET /api/v1/pulse/report?hours=24` accepts 24, 168 or 720 UTC hourly bins,
  including the current partial hour. Use HTTPS with an Authorization Bearer
  header. The private dashboard sends that header and refreshes the report.
- Active tabs expire after 50 seconds without a report. A paused or inactive
  tab leaves the live count. Session state expires after 30 minutes of silence
  or one day. The last session codes and sequence numbers exist in memory only.
- An isolated worker saves changed hourly aggregates in `DATA_DIR/pulse/`
  every ten seconds and at graceful shutdown. Retention is 720 hourly bins.
  A restart clears the current live set. Returning tabs start new sessions.
  Check the report's storage flag for write errors. A bounded queue and rate
  limits shed excess traffic without blocking game handlers.

### Friends and island visits

The existing Ekza directory returns opted-in public identities for a name,
`@handle` or `#number`. A signed-in player can also send a request from a
verified profile in their current room. Use the stable eight-digit tag to
address a request, never the editable display name. The server verifies the
socket owner and binds the tag to the Registry account.

Send `friends request` with the signed-in player's `accountId` and an operation.

| Operation | Additional fields | Result |
| --- | --- | --- |
| `list` | None | Friends, received and sent requests, privacy settings |
| `request`, `cancel`, `accept`, `decline`, `remove` | `tag` | Updated list after a permitted transition |
| `settings` | `online`, `visits` (both booleans) | Updated list and settings |
| `visit` | `tag` | `{visit}` for a confirmed friend who allows visitors |
| `play` | `tag`, `game`, game-specific `arena` | Updated list with pending game invitations |
| `join_game` | `invitation` | `{game, arena?}` for the intended recipient only |
| `decline_game`, `cancel_game` | `invitation` | Recipient declines or sender cancels, returning the updated list |
| `leave_game` | None | Cancels invitations sent from the current socket and returns the list |

Only the recipient can accept. Pending and search results never receive global
online presence or home addresses. Accepted friends see a single online flag
across devices. Both sharing settings start enabled for friends. Hiding status
does not hide an avatar from people already in the same room. The service
limits each account to 128 friends and 40 outstanding requests per direction.
A `friends changed` event asks connected clients to refresh their own list.
Clients refresh visible lists every ten seconds and do not persist a social graph.

Use the authenticated room claim `1/visit/<visit>` and the read-only
`home request` payload `{op:"open",invite:visit}`. The server verifies access
on entry and reads. It can initialize the owner's island on the first permitted
visit. Removing a friend or closing visits ends those live visits. The separate
guest invite never travels to the friend through this protocol. Anyone who
already has a guest link can still use it independently.

The additive tables `friend_profiles`, `friend_links` and `home_channels`
use the same private SQLite file and backup procedure as My Space. After a
debug build, run `node e2e/friends.mjs` for a loopback-only simulation.

#### Play together

Send `play` to an accepted friend who is visibly online. For `nightshift`,
use the current private lobby's logical `node.code` as `arena`. For `duel`,
use the same random 32-character lowercase hex key at both seats. For `life`,
omit `arena` to join the shared terrace. Never send a URL or seat credential.

A directory response includes `games` only when invitations are pending.
Each item has `id`, the other player's `tag`, `game`, `sent` and remaining
`ttl` in seconds. Use the ID as `invitation` to respond. Only a successful
`join_game` returns the lobby address and consumes the invitation. Both
accounts are checked again at acceptance. A decline sends `game declined`
with only the invitation ID to the originating socket.

Invitations are kept in memory for up to two minutes. Send `leave_game`
when the host leaves. Host disconnect, logout, removing a friend and server
restart also revoke pending invitations. A sender can invite up to three
friends at once, with one opponent per duel. Wait 15 seconds before sending
another invitation to the same friend.
