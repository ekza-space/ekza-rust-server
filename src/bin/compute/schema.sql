-- Run once, only in the isolated ekza_compute_pilot database.
BEGIN;
DO $$ BEGIN
  IF current_database() <> 'ekza_compute_pilot' THEN
    RAISE EXCEPTION 'expected isolated pilot database';
  END IF;
END $$;
CREATE SCHEMA compute;
REVOKE ALL ON SCHEMA compute FROM PUBLIC;
SET LOCAL search_path = compute, pg_catalog;

-- One pilot partition, profile, application and operator-approved slot per
-- installation. Timestamps for hot-path comparisons are UTC epoch milliseconds.
CREATE TABLE regional_owners (
  partition_id text PRIMARY KEY CHECK(partition_id='guide.v1'),
  epoch bigint NOT NULL, owner_id text NOT NULL
);
CREATE TABLE installations (
  id text PRIMARY KEY,
  group_id text NOT NULL UNIQUE,
  operator_ref text NOT NULL CHECK(length(operator_ref) BETWEEN 1 AND 96),
  key_hash bytea NOT NULL UNIQUE CHECK(octet_length(key_hash)=32),
  manifest text NOT NULL CHECK(manifest ~ '^[0-9a-f]{64}$'),
  forecast_ms integer NOT NULL CHECK(forecast_ms BETWEEN 1 AND 14500),
  grant_version integer NOT NULL DEFAULT 1 CHECK(grant_version>0),
  expires_at timestamptz NOT NULL,
  revoked_at timestamptz,
  next_epoch integer NOT NULL DEFAULT 0
);
CREATE TABLE sessions (
  id text PRIMARY KEY, installation text NOT NULL REFERENCES installations(id),
  boot_id text NOT NULL, epoch integer NOT NULL, grant_version integer NOT NULL,
  last_seq integer NOT NULL, seen_ms bigint NOT NULL, status text NOT NULL,
  closed_ms bigint, vram_mib integer, gpu_percent integer,
  UNIQUE(installation,boot_id), UNIQUE(installation,epoch)
);
CREATE UNIQUE INDEX one_session ON sessions(installation) WHERE closed_ms IS NULL;
CREATE TABLE jobs (
  id text PRIMARY KEY, turn_id text NOT NULL UNIQUE, fingerprint bytea NOT NULL,
  owner_epoch bigint NOT NULL, created_ms bigint NOT NULL, deadline_ms bigint NOT NULL,
  subject_ref text NOT NULL, author_ref text NOT NULL, policy_version integer NOT NULL,
  state text NOT NULL, fence integer NOT NULL DEFAULT 0, reason text,
  winner text, withdrawn boolean NOT NULL DEFAULT false
);
CREATE INDEX job_retention ON jobs(created_ms);
CREATE TABLE attempts (
  id text PRIMARY KEY, job_id text NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  installation text NOT NULL REFERENCES installations(id), session_id text NOT NULL REFERENCES sessions(id),
  operator_ref text NOT NULL, grant_version integer NOT NULL, epoch integer NOT NULL,
  fence integer NOT NULL CHECK(fence IN (1,2)), offered_ms bigint NOT NULL,
  started_ms bigint, ended_ms bigint, reason text, finish_digest bytea,
  UNIQUE(job_id,fence), UNIQUE(job_id,id)
);
CREATE UNIQUE INDEX one_live_attempt ON attempts(job_id) WHERE ended_ms IS NULL;
CREATE UNIQUE INDEX one_busy_slot ON attempts(installation) WHERE ended_ms IS NULL;
ALTER TABLE jobs ADD FOREIGN KEY (id,winner) REFERENCES attempts(job_id,id) DEFERRABLE INITIALLY DEFERRED;
CREATE TABLE usage_attempts (
  attempt_id text PRIMARY KEY REFERENCES attempts(id) ON DELETE CASCADE,
  reported_input integer, reported_output integer, measured_ms bigint,
  result text NOT NULL
);
CREATE TABLE receipts (
  job_id text PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
  attempt_id text NOT NULL, reply_id text NOT NULL UNIQUE,
  outcome text NOT NULL CHECK (outcome IN ('committed','published','acknowledged','discarded')),
  committed_ms bigint, published_ms bigint, ack_ms bigint,
  FOREIGN KEY(job_id,attempt_id) REFERENCES attempts(job_id,id) ON DELETE CASCADE
);
CREATE TABLE inbox (
  event_id text PRIMARY KEY, job_id text NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  digest bytea NOT NULL, processed_ms bigint NOT NULL
);
CREATE VIEW operator_totals AS
  SELECT a.operator_ref, count(*) AS attempts, count(u.measured_ms) AS started,
    sum(u.measured_ms) AS measured_ms, sum(u.reported_input) AS reported_input,
    sum(u.reported_output) AS reported_output,
    count(r.committed_ms) AS committed, count(r.published_ms) AS published, count(r.ack_ms) AS acknowledged
  FROM attempts a JOIN usage_attempts u ON a.id=u.attempt_id
  LEFT JOIN receipts r ON r.attempt_id=a.id GROUP BY a.operator_ref;
COMMIT;
