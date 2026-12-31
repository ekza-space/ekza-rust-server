# Ekza Compute · local pilot

This binary is opt-in. The normal Room server and Education dispatch path do not start a scheduler.
It only listens on IPv4 loopback, uses one PostgreSQL connection, and owns one trusted Guide partition.
The matching protocol and single-slot Node agent live in the Space core repository under
`docs/compute` and `scripts/characters/compute-agent.mjs`.

## Repeatable check

Run from the root of the server checkout with Rust 1.89, Node 22.13+ and Docker.
The fixture expects the local image `postgres:17-alpine` and will not pull it.

```sh
cargo test --locked --lib compute::
cargo build --locked --features compute --bin compute
node --test e2e/compute/pilot.test.mjs
```

The test creates its own PostgreSQL container on a random loopback port with a temporary
in-memory data directory. It applies `src/bin/compute/schema.sql`, enrolls two synthetic
installations, starts the debug binary and tests the ten HTTP operations, a second owner,
retries, revocation, restart and the absence of prompt, answer and raw key markers in a dump.
It stops the process and container on exit. No existing database, model or keys are used.

## Boundaries

* The binary requires EKZA_COMPUTE_PG_PORT, EKZA_COMPUTE_PG_USER, EKZA_COMPUTE_PG_PASSWORD,
  EKZA_COMPUTE_PORT and EKZA_COMPUTE_APP_KEY_FILE. The database is fixed to `ekza_compute_pilot`.
  No production DSN, remote database, public listener, automatic schema migration or fallback.
* One installation per independent group. Its key is a random 32-byte value encoded as lowercase hex.
  The database holds SHA-256 over that hex string. The application uses a separate random key.
  The seeded policy is specific to the example catalog entry `orbit-kitten`, `studio-1`,
  policy 7, profile `guide.gemma4.v1`. Operators must pin the manifest and local model digest.
  Do not point the fixture at an existing service or enroll real participants.
* An exclusive PostgreSQL session lock protects the partition. Every write also checks the
  owner epoch. Connection loss or an uncertain commit requires a fresh process. New ownership
  retires old assignments. Revoke an installation by setting revoked_at and increasing
  grant_version together. Known refusals and stale sessions fail closed.
* Only live text lives in Rust memory. The database stores metadata, keyed fingerprints and
  usage, with no workload bodies. `compute.operator_totals` separates raw attempts, measured
  duration, reported tokens, committed replies, published replies and originating client ACKs.
  None of these counters authorizes rewards.
* This is a throwaway test database. For persistent use, add retention enforcement, provisioning,
  admission controls at ingress, process supervision, clock monitoring, a secure transport,
  migration and restore rehearsals. Do not expose the loopback HTTP endpoint on a public interface.
