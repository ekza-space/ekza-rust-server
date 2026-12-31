import { createHash, randomBytes } from "node:crypto";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const token = () => randomBytes(32).toString("hex");
export const turnId = () => randomBytes(16).toString("hex");
const hash = (value) => createHash("sha256").update(value).digest("hex");

// Private, ephemeral database. No inherited DSN, application key or operator identity.
export async function pilot(t) {
  const directory = mkdtempSync(join(tmpdir(), "ekza-compute-"));
  const app = token(),
    manifest = token(),
    a = token(),
    b = token();
  const keyFile = join(directory, "app.key");
  writeFileSync(keyFile, app, { mode: 0o600 });
  const password = token();
  const database = "ekza_compute_pilot";
  const docker = (args, input) =>
    execFileSync("docker", args, {
      input,
      encoding: "utf8",
      timeout: 30000,
      env: { ...process.env, POSTGRES_PASSWORD: password },
    }).trim();
  let container, processHandle, port;
  const stop = async () => {
    if (processHandle?.exitCode === null && processHandle.signalCode === null) {
      const closed = once(processHandle, "exit");
      processHandle.kill();
      await closed;
    }
  };
  t.after(async () => {
    await stop();
    rmSync(directory, { force: true, recursive: true });
    if (container) docker(["stop", "-t", "1", container]);
  });
  container = docker([
    "run",
    "--rm",
    "-d",
    "--pull=never",
    "--tmpfs",
    "/var/lib/postgresql/data",
    "-e",
    "POSTGRES_PASSWORD",
    "-e",
    "POSTGRES_DB=" + database,
    "-p",
    "127.0.0.1::5432",
    "postgres:17-alpine",
  ]);
  const pgPort = docker(["port", container, "5432/tcp"]).split(":").at(-1);
  const exec = (...args) => ["exec", "-i", container, ...args];
  const sql = (input) =>
    docker(
      exec("psql", "-X", "-qAt", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", database),
      "SET search_path=compute,pg_catalog; " + input
    );
  for (let i = 0; ; i++) {
    await sleep(150);
    try {
      docker(exec("pg_isready", "-q", "-U", "postgres", "-h", "127.0.0.1"));
      break;
    } catch (e) {
      if (i >= 90) throw e;
    }
  }
  sql(readFileSync(join(root, "src/bin/compute/schema.sql"), "utf8"));
  for (const [node, key] of [
    ["a", a],
    ["b", b],
  ]) {
    sql(
      "INSERT INTO installations(id,group_id,operator_ref,key_hash,manifest,forecast_ms,expires_at) VALUES ('" +
        node +
        "','gpu-" +
        node +
        "','owner-" +
        node +
        "',decode('" +
        hash(key) +
        "','hex'),'" +
        manifest +
        "',6000,now()+interval '1 hour')"
    );
  }
  async function start(expectDenied = false) {
    const child = spawn(join(root, "target/debug/compute"), [], {
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        EKZA_COMPUTE_PG_PASSWORD: password,
        EKZA_COMPUTE_PG_USER: "postgres",
        EKZA_COMPUTE_PG_PORT: pgPort,
        EKZA_COMPUTE_PORT: "0",
        EKZA_COMPUTE_APP_KEY_FILE: keyFile,
      },
    });
    let errors = "";
    child.stderr.on("data", (chunk) => {
      errors += chunk;
    });
    const ready = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        child.kill();
        reject(new Error("pilot startup timeout"));
      }, 5000);
      child.on("error", reject);
      child.once("exit", () => {
        clearTimeout(timer);
        resolve(null);
      });
      child.stdout.once("data", (chunk) => {
        clearTimeout(timer);
        resolve(Number(/port (\d+)/.exec(chunk)?.[1]));
      });
    });
    if (expectDenied) {
      if (ready) child.kill();
      return !ready && errors.includes("409");
    }
    if (!ready) throw new Error(errors || "Compute did not start");
    processHandle = child;
    port = ready;
    return ready;
  }
  await start();
  return {
    app,
    a,
    b,
    manifest,
    directory,
    start,
    stop,
    sql,
    get port() {
      return port;
    },
    dump: () => docker(exec("pg_dump", "-U", "postgres", database)),
  };
}
