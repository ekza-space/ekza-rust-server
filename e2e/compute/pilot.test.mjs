import { test } from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { pilot, turnId } from "./fixture.mjs";

test(
  "regional pilot with real PostgreSQL, two installations, replay and restart",
  { timeout: 45000 },
  async (t) => {
    const p = await pilot(t);
    const { a, b, manifest: manifest_digest, app, sql } = p;
    const profile = "guide.gemma4.v1";
    async function send(key, path, body, status = 200, headers = {}) {
      const r = await fetch("http://127.0.0.1:" + p.port + "/v1/" + path, {
        headers: {
          authorization: "Bearer " + key,
          "content-type": "application/json",
          ...(body?.turn_id && { "Idempotency-Key": body.turn_id }),
          ...headers,
        },
        method: body ? "POST" : "GET",
        body: JSON.stringify(body),
        signal: AbortSignal.timeout(11500),
      });
      const data = r.status === 204 ? null : await r.json();
      assert.equal(r.status, status, path + " " + r.status + " " + data?.code);
      return data;
    }
    assert.equal(await p.start(true), true);
    const open = () => ({ profile, manifest_digest, boot_id: randomUUID() });
    const boot = open();
    await send(app, "sessions", boot, 401);
    await send(a, "sessions", boot, 403, { origin: "http://untrusted.invalid" });
    await send(a, "sessions", { ...boot, manifest_digest: "0".repeat(64) }, 403);
    const s = await send(a, "sessions", boot);
    assert.deepEqual(await send(a, "sessions", boot), s);
    await send(a, "sessions", open(), 409);
    const bootB = open();
    const u = await send(b, "sessions", bootB);
    const pulse = (key, sess, seq, expected = 200) =>
      send(
        key,
        "sessions/" + sess.session_id + "/heartbeat",
        { epoch: sess.epoch, seq, status: "ready" },
        expected
      );
    await pulse(a, s, 1);
    await pulse(a, s, 1, 409);
    await pulse(b, s, 2, 404);
    await pulse(b, u, 1);
    const poll = (key, sess, status) =>
      send(key, "sessions/" + sess.session_id + "/offers", { epoch: sess.epoch }, status);
    const offerA = poll(a, s);
    const question = "private-question-" + turnId();
    const answer = "private-answer-" + turnId();
    const create = () => ({
      profile,
      turn_id: turnId(),
      input: { prompt: question, system: "private instruction" },
      subject_ref: "orbit-kitten",
      author_ref: "studio-1",
      budget_ms: 15000,
      policy_version: 7,
      expires_at: new Date(Date.now() + 15000).toISOString(),
    });
    const j = create();
    await send(a, "jobs", j, 401);
    await send(app, "jobs", { ...j, expires_at: "2020-01-01T00:00:00Z" }, 410);
    const [job, replay] = await Promise.all([send(app, "jobs", j, 202), send(app, "jobs", j, 202)]);
    assert.deepEqual(job, replay);
    await send(app, "jobs", { ...j, budget_ms: 9000 }, 409);
    const path = "jobs/" + job.job_id;
    const first = await offerA;
    assert.equal(first.input, undefined);
    const claim = (sess, offer) => ({ epoch: sess.epoch, session_id: sess.session_id, fence: offer.fence });
    const endpoint = (offer) => "attempts/" + offer.attempt_id;
    const accept = (key, sess, offer, status) =>
      send(key, endpoint(offer) + "/accept", claim(sess, offer), status);
    await accept(b, s, first, 404);
    assert.deepEqual((await accept(a, s, first)).input, j.input);
    assert.deepEqual((await accept(a, s, first)).input, j.input);
    const observer = send(app, path + "?wait_ms=3000");
    const secondOffer = poll(b, u);
    const fail = { ...claim(s, first), outcome: "failed", reason: "device_error" };
    await send(a, endpoint(first) + "/finish", fail, 204);
    const second = await secondOffer;
    assert.equal(second.fence, 2);
    assert.deepEqual((await accept(b, u, second)).input, j.input);
    await send(a, endpoint(first) + "/finish", fail, 204);
    const generated = {
      ...claim(u, second),
      outcome: "generated",
      model_result: { reply: answer, action: "ask", target: 1 },
      input_tokens: 10,
      output_tokens: 8,
    };
    await send(b, endpoint(second) + "/finish", { ...generated, reward: 999 }, 400);
    const finish = () => send(b, endpoint(second) + "/finish", generated, 204);
    await Promise.all([finish(), finish()]);
    await send(b, endpoint(second) + "/finish", { ...generated, input_tokens: 42 }, 409);
    const view = await observer;
    assert.equal(view.model_result.reply, answer);
    const turn = "turns/" + j.turn_id;
    const meta = await send(app, turn);
    assert.equal(meta.operator_ref, "owner-b");
    assert.equal(meta.use_allowed, true);
    const reply_id = turnId();
    const event = (kind) => ({ event_id: randomUUID(), attempt_id: second.attempt_id, reply_id, kind });
    const commit = event("committed");
    const ev = (body, status = 204) => send(app, path + "/events", body, status);
    await ev(event("published"), 409);
    await ev(commit);
    await ev(commit);
    await ev({ ...commit, kind: "published" }, 409);
    await send(app, path, undefined, 410);
    await ev(event("published"));
    await ev(event("acknowledged"));
    assert.equal(sql("SELECT count(*) FROM usage_attempts"), "2");
    assert.equal(sql("SELECT acknowledged FROM operator_totals WHERE operator_ref='owner-b'"), "1");

    const next = async (key, sess) => {
      const offered = poll(key, sess);
      const q = create();
      const id = (await send(app, "jobs", q, 202)).job_id;
      return { path: "jobs/" + id, q, offer: await offered };
    };
    const cancel = await next(a, s);
    await accept(a, s, cancel.offer);
    await send(app, cancel.path + "/cancel", { reason: "forgotten" }, 204);
    await accept(a, s, cancel.offer, 404);
    const revoked = await next(a, s);
    sql("UPDATE installations SET revoked_at=now(),grant_version=grant_version+1 WHERE id='a'");
    await accept(a, s, revoked.offer, 403);
    assert.equal((await send(app, revoked.path)).state, "cancelled");
    const interrupted = await next(b, u);
    await accept(b, u, interrupted.offer);
    await p.stop();
    await p.start();
    assert.equal((await send(app, interrupted.path)).reason, "lost_owner");
    assert.equal((await send(app, "jobs", interrupted.q, 202)).job_id, interrupted.path.split("/")[1]);
    await send(b, "sessions", bootB, 409);
    await send(b, "sessions", open());
    await pulse(b, u, 2, 404);
    assert.equal((await send(app, turn)).outcome, "acknowledged");
    await ev(commit);
    assert.equal(sql("SELECT count(*) FROM attempts WHERE ended_ms IS NULL"), "0");
    const orphan = create();
    await send(app, "jobs", orphan, 202);
    assert.equal((await send(app, "turns/" + orphan.turn_id)).state, "expired");
    const dump = p.dump();
    for (const secret of [question, answer, "private instruction", a, b, app])
      assert.equal(dump.includes(secret), false);
  }
);
