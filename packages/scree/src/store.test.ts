import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { native } from "./native";
import { Store } from "./store";

let dir: string;
let db: Store;

beforeEach(async () => {
  dir = mkdtempSync(join(tmpdir(), "scree-"));
  db = await Store.open(dir);
});
afterEach(async () => {
  await db.close();
  rmSync(dir, { recursive: true, force: true });
});

const doc = (n: number, text = "") => JSON.stringify({ n, text });

test("saves, reads, deletes and reopens", async () => {
  await db.save([
    ["a", doc(1)],
    ["b", doc(2, 'තේ "quoted"\n\u001e 🪨')],
  ]);
  await db.save([["a", undefined]]);
  await db.close();
  db = await Store.open(dir);
  expect(db.get("a")).toBeUndefined();
  expect(db.getDoc("b")).toEqual({ n: 2, text: 'තේ "quoted"\n\u001e 🪨' });
  expect(native.count(db.db)).toBe(1);
});

test("a cached document never outlives a save", async () => {
  await db.save([["a", doc(0)]]);
  for (let n = 1; n < 200; n++) {
    for (let i = 0; i < 3; i++) expect(db.getDoc("a")).toEqual({ n: n - 1, text: "" });
    const saved = db.save([["a", doc(n)]]);
    // Read while it is on its way, in the hope of caching the old one.
    await Promise.resolve();
    for (let i = 0; i < 3; i++) db.getDoc("a");
    await saved;
    expect(db.getDoc("a")).toEqual({ n, text: "" });
  }
  await db.save([["a", undefined]]);
  expect(db.getDoc("a")).toBeUndefined();
});

test("a shared document can't be changed", async () => {
  await db.save([["a", JSON.stringify({ deep: { list: [1] } })]]);
  db.getDoc("a");
  db.getDoc("a");
  const shared = db.getDoc("a") as { deep: { list: number[] } };
  expect(() => shared.deep.list.push(2)).toThrow();
});

test("the cache stays within its limit and still answers right", async () => {
  await db.close();
  db = await Store.open(dir, "batch", 2_000);
  await db.save(Array.from({ length: 500 }, (_, n) => [`k${n}`, doc(n)]));
  for (let round = 0; round < 4; round++)
    for (let n = 0; n < 500; n++) expect(db.getDoc(`k${n}`)).toEqual({ n, text: "" });
});

test("many saves in one turn go over in pieces and all arrive", async () => {
  const text = "x".repeat(300);
  await Promise.all(Array.from({ length: 5_000 }, (_, n) => db.save([[`k${n}`, doc(n, text)]])));
  for (let n = 0; n < 5_000; n++) expect(db.get(`k${n}`)).toBe(doc(n, text));
});

test("keys of every length and script are found", async () => {
  const keys = ["a", "තේ", "🪨"].flatMap((c) => [1, 63, 64, 83, 84, 85, 249, 250, 251, 252, 253, 254, 255, 256, 257, 900].map((n) => c.repeat(n)));
  await db.save(keys.map((k, n) => [k, doc(n)]));
  keys.forEach((k, n) => expect(db.get(k)).toBe(doc(n)));
  for (const k of keys) expect(db.get(`${k}!`)).toBeUndefined();
  expect(db.get("")).toBeUndefined();
});

test("a closed database says so", async () => {
  await Promise.all([db.close(), db.close()]);
  expect(() => db.get("a")).toThrow("the database is closed");
  await expect(db.save([["a", doc(1)]])).rejects.toThrow("the database is closed");
});

test("a save that can't be made is refused, and the next one works", async () => {
  await expect(db.save([["a\x1fb", doc(1)]])).rejects.toThrow("control characters");
  await expect(db.save([["k".repeat(70_000), doc(1)]])).rejects.toThrow("65,535");
  await db.save([["a", doc(1)]]);
  expect(db.get("a")).toBe(doc(1));
  // Answered in turn: the refused one doesn't take the place of one before it.
  const first = db.save([["first", doc(1, "x".repeat(40_000))]]);
  const refused = db.save([["k".repeat(70_000), doc(1)]]);
  const results = await Promise.allSettled([first, refused]);
  expect(results.map((r) => r.status)).toEqual(["fulfilled", "rejected"]);
});

test("the process waits for a save, and then ends", async () => {
  const code = `
    const { Store } = await import(${JSON.stringify(join(import.meta.dir, "store.ts"))});
    (await Store.open(${JSON.stringify(join(dir, "other"))})).save([["a", "1"]]).then(() => console.log("saved"));
  `;
  const p = Bun.spawn([process.execPath, "-e", code], { stdout: "pipe" });
  expect(await new Response(p.stdout).text()).toBe("saved\n");
  expect(await p.exited).toBe(0);
});

test("a worker that is stopped lets go of its database", async () => {
  const path = join(dir, "other");
  const code = `
    const { Store } = await import(${JSON.stringify(join(import.meta.dir, "store.ts"))});
    globalThis.db = await Store.open(${JSON.stringify(path)});
    await globalThis.db.save([["a", "1"]]);
    postMessage("saved");
    setInterval(() => {}, 1000);
  `;
  const worker = new Worker(URL.createObjectURL(new Blob([code], { type: "text/javascript" })));
  await new Promise((resolve, reject) => {
    worker.onmessage = resolve;
    worker.onerror = reject;
  });
  worker.terminate();
  let again: Store | undefined;
  for (let i = 0; i < 100 && again === undefined; i++) {
    await Bun.sleep(20);
    try {
      again = await Store.open(path);
    } catch {}
  }
  expect(again?.get("a")).toBe("1");
  await again?.close();
});
