// scree, bun:sqlite and lmdb-js on the same documents, with the same safety: a
// save counts once it is on disk. The databases take turns in every round, so a
// slow moment of the machine hits all of them. Beside them is the floor: the
// same bytes written to a plain file, with no database.
//
//   bun run bench            about a minute
//   ROUNDS=15 bun run bench  steadier

import { Database } from "bun:sqlite";
import { closeSync, fdatasyncSync, fsyncSync, mkdtempSync, openSync, rmSync, writeSync } from "node:fs";
import { cpus } from "node:os";
import { join } from "node:path";
import { open } from "lmdb";
import { native } from "../packages/scree/src/native";
import { Store } from "../packages/scree/src/store";

const ROUNDS = Number(process.env.ROUNDS ?? 9);
const DOCS = 100_000;

// On the disk of this folder: the system's temporary folder may be in memory.
const dir = mkdtempSync(join(import.meta.dir, "data-"));
process.on("exit", () => rmSync(dir, { recursive: true, force: true }));

const doc = (i: number) => ({
  id: `u${i}`,
  name: `User ${i}`,
  email: `user${i}@example.com`,
  age: i % 90,
  plan: "free",
  city: "Galle",
  createdAt: 1798600000000 + i,
  tags: ["a", "b"],
});
const json = (i: number) => JSON.stringify(doc(i));

const scree = await Store.open(join(dir, "scree"), "batch");

const sqlite = new Database(join(dir, "sqlite.db"));
sqlite.run("PRAGMA journal_mode = WAL");
sqlite.run("PRAGMA synchronous = FULL"); // Every commit waits for the disk.
sqlite.run("CREATE TABLE docs (id TEXT PRIMARY KEY, json TEXT) WITHOUT ROWID");
const insert = sqlite.prepare("INSERT INTO docs VALUES (?, ?)");
const select = sqlite.query<{ json: string }, [string]>("SELECT json FROM docs WHERE id = ?");

// Without overlappingSync, a put is confirmed after the flush instead of before it.
const lmdb = open({ path: join(dir, "lmdb"), compression: false, overlappingSync: false });

// Zeros first, because overwriting is the fastest a safe write gets.
const floor = openSync(join(dir, "floor"), "w+");
const FLOOR = 32 << 20;
writeSync(floor, new Uint8Array(FLOOR), 0, FLOOR, 0);
fsyncSync(floor);
let floorAt = 0;
function floorWrite(text: string) {
  if (floorAt + text.length > FLOOR) floorAt = 0;
  floorAt += writeSync(floor, text, floorAt);
  fdatasyncSync(floor);
}

type Runs = Record<string, () => unknown>;

/** Microseconds per operation: the middle round, and the fastest and slowest. */
async function compare(title: string, operations: number, runs: Runs) {
  const times: Record<string, number[]> = {};
  for (let round = -1; round < ROUNDS; round++) {
    for (const [name, run] of Object.entries(runs)) {
      const start = Bun.nanoseconds();
      await run();
      const each = (Bun.nanoseconds() - start) / operations / 1000;
      if (round >= 0) (times[name] ??= []).push(each); // The first is a warm-up.
    }
  }
  console.log(`\n${title}`);
  for (const [name, t] of Object.entries(times)) {
    t.sort((a, b) => a - b);
    const mid = t[t.length >> 1]!;
    const rate = Math.round(1e6 / mid).toLocaleString("en");
    console.log(
      `  ${name.padEnd(34)}${mid.toFixed(2).padStart(8)} µs  ${`${rate}/s`.padStart(13)}   (${t[0]!.toFixed(2)} to ${t.at(-1)!.toFixed(2)})`,
    );
  }
}

let sink = 0;
let id = 0;
const texts = Array.from({ length: 1000 }, (_, i) => json(i));

console.log(`${process.platform} ${process.arch}, ${cpus()[0]?.model}, Bun ${Bun.version}, ${ROUNDS} rounds`);

const all = Array.from({ length: DOCS }, () => id++);
await scree.save(all.map((i) => [`u${i}`, json(i)]));
sqlite.transaction(() => all.forEach((i) => insert.run(`u${i}`, json(i))))();
await lmdb.transaction(() => all.forEach((i) => void lmdb.put(`u${i}`, doc(i))));
const keys = all.map((i) => `u${(i * 7919) % DOCS}`); // Every one, out of order.
const some = keys.slice(0, 20_000);

const age = (d: unknown) => (d as { age: number }).age;
await compare("Read one document by id, from the engine", DOCS, {
  scree: () => keys.forEach((k) => (sink += age(JSON.parse(scree.get(k)!)))),
  "bun:sqlite": () => keys.forEach((k) => (sink += age(JSON.parse(select.get(k)!.json)))),
  "lmdb-js": () => keys.forEach((k) => (sink += age(lmdb.get(k)))),
  "floor: text in and out, and parse": () =>
    keys.forEach((k, i) => (sink += age(JSON.parse(native.echo(scree.db, k, texts[i % 1000]!))))),
});

await compare("Read a document that was read before", some.length, {
  "scree, from its cache": () => some.forEach((k) => (sink += age(scree.getDoc(k)))),
  "bun:sqlite": () => some.forEach((k) => (sink += age(JSON.parse(select.get(k)!.json)))),
  "lmdb-js": () => some.forEach((k) => (sink += age(lmdb.get(k)))),
});

const ONE = 1000;
await compare("Safe save, one at a time", ONE, {
  scree: async () => {
    for (let n = 0; n < ONE; n++) await scree.save([[`u${++id}`, json(id)]]);
  },
  "bun:sqlite": () => {
    for (let n = 0; n < ONE; n++) insert.run(`u${++id}`, json(id));
  },
  "lmdb-js": async () => {
    for (let n = 0; n < ONE; n++) await lmdb.put(`u${++id}`, doc(id));
  },
  "floor: write and flush a file": () => {
    for (let n = 0; n < ONE; n++) floorWrite(json(++id) + "record header, 24 bytes ");
  },
});

const MANY = 20_000;
for (const together of [100, 1000]) {
  const callers = (save: (i: number) => Promise<unknown>) =>
    Promise.all(
      Array.from({ length: together }, async () => {
        for (let n = 0; n < MANY / together; n++) await save(++id);
      }),
    );
  const transaction = sqlite.transaction(() => {
    for (let n = 0; n < together; n++) insert.run(`u${++id}`, json(id));
  });
  await compare(`Safe save, ${together} at once`, MANY, {
    scree: () => callers((i) => scree.save([[`u${i}`, json(i)]])),
    "bun:sqlite, one transaction": () => {
      for (let n = 0; n < MANY / together; n++) transaction();
    },
    "lmdb-js": () => callers((i) => lmdb.put(`u${i}`, doc(i))),
    "floor: write and flush a file": () => {
      for (let n = 0; n < MANY / together; n++) {
        let text = "";
        for (let m = 0; m < together; m++) text += json(++id) + "record header, 24 bytes ";
        floorWrite(text);
      }
    },
  });
}

closeSync(floor);
await scree.close();
sqlite.close();
await lmdb.close();
process.exit(sink === 0 ? 1 : 0);
