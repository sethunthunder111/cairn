import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdtempSync, readdirSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { z } from "zod";
import { native } from "./native";
import { type Changed, type Code, collection, type Doc, ScreeError, scree } from "./scree";

const Player = z.object({
  id: z.string(),
  email: z.email(),
  name: z.string(),
  coins: z.number().int().default(0),
  tags: z.array(z.string()).default([]),
  address: z.object({ city: z.string().optional(), zip: z.string() }).optional(),
  born: z.coerce.date().optional(),
});
const Match = z.object({ id: z.string(), playerId: z.string(), score: z.number() });

let dir: string;
const open = (path = dir) =>
  scree(path, {
    players: collection(Player, { unique: ["email"], index: ["coins", "born"] }),
    matches: collection(Match, { index: ["playerId"] }),
  });
let db: Awaited<ReturnType<typeof open>>;

beforeEach(async () => {
  dir = mkdtempSync(join(tmpdir(), "scree-"));
  db = await open();
});
afterEach(async () => {
  await db.close();
  rmSync(dir, { recursive: true, force: true });
});
const reopen = async () => {
  await db.close();
  db = await open();
};

const will = { email: "will@example.com", name: "Will" };
const tenuka = { email: "tenuka@example.com", name: "Tenuka" };

/** Expects a ScreeError with this code, and maybe this field. */
async function fails(what: Promise<unknown> | PromiseLike<unknown> | (() => unknown), code: Code, field?: string) {
  let error: unknown;
  try {
    await (typeof what === "function" ? what() : what);
  } catch (e) {
    error = e;
  }
  expect(error).toBeInstanceOf(ScreeError);
  expect(error).toMatchObject(field === undefined ? { code } : { code, field });
}

test("the everyday calls", async () => {
  const { players } = db;
  const a = await players.insert({ ...will, coins: 100, born: new Date(0) });
  expect(a).toEqual({ id: a.id, ...will, coins: 100, tags: [], born: new Date(0) });
  expect(await players.get(a.id)).toEqual(a);
  expect(await players.get({ email: will.email })).toEqual(a);
  expect(await players.get("nobody")).toBeUndefined();
  expect(await players.get({ email: "nobody@example.com" })).toBeUndefined();

  const b = await players.put({ id: "b", ...tenuka });
  expect(await players.getMany([b.id, "nobody", a.id])).toEqual([b, undefined, a]);

  const c = await players.update(a.id, {
    name: "W",
    coins: { $inc: 5 },
    tags: { $push: "x" },
    "address.zip": "80000",
    born: { $unset: true },
  });
  expect(c).toEqual({ id: a.id, email: will.email, name: "W", coins: 105, tags: ["x"], address: { zip: "80000" } });
  expect((await players.update(a.id, { tags: { $pull: "x" } })).tags).toEqual([]);

  await reopen();
  expect(await db.players.get(a.id)).toEqual({ ...c, tags: [] });
  expect(await db.players.delete(a.id)).toBe(true);
  expect(await db.players.delete(a.id)).toBe(false);
  expect(await db.players.find()).toEqual([b]);
});

test("what is wrong is refused, and nothing of it is kept", async () => {
  const { players, matches } = db;
  const a = await players.insert({ id: "a", ...will });
  await fails(players.insert({ id: "a", ...tenuka }), "unique", "id");
  await fails(players.insert({ ...tenuka, email: will.email }), "unique", "email");
  await fails(players.insert({ ...tenuka, coins: 1.5 }), "invalid", "coins");
  await fails(players.insert({ ...tenuka, id: "a\nb" }), "invalid", "id");
  await fails(players.insert({ ...tenuka, id: "" }), "invalid", "id");
  await fails(players.update("nobody", { name: "x" }), "not_found");
  await fails(players.update("a", { coins: 0.5 }), "invalid", "coins");
  await fails(players.update("a", { id: "b" } as never), "invalid", "id");
  await fails(players.update("a", { name: { $inc: 1 } } as never), "invalid", "name");
  await fails(players.update("a", { coins: 1 }, { if: { name: "Someone" } }), "conflict");
  await fails(matches.insert({ playerId: "a", score: Number.NaN }), "invalid", "score");
  await fails(players.insertMany([tenuka, { ...will, name: "again" }]), "unique", "email");
  await fails(players.insertMany([tenuka, tenuka]), "unique", "email");
  await fails(() => players.find({ email: undefined }), "invalid", "email");
  await fails(() => players.find({ coins: { $near: 3 } } as never), "invalid", "coins");
  await fails(players.get({ name: "Will" }), "invalid", "name");
  expect(await players.find()).toEqual([a]);
  await fails(open(), "locked");
  await db.close();
  await fails(players.insert(tenuka), "closed");
  await fails(players.get("b"), "closed");
  await fails(players.find(), "closed");
});

test("a value that JSON would change is refused", async () => {
  const path = join(dir, "any");
  const db = await scree(path, { things: collection(z.object({ id: z.string(), v: z.any() })) });
  for (const v of [Number.NaN, Number.POSITIVE_INFINITY, new Map(), 1n, () => {}, [undefined], new Date(Number.NaN)]) {
    await fails(db.things.insert({ v }), "invalid");
  }
  const input = { deep: [{ a: null, gone: undefined }] };
  const saved = await db.things.insert({ id: "a", v: input });
  expect(saved.v).toEqual({ deep: [{ a: null }] });
  expect(Object.isFrozen(input)).toBe(false); // It belongs to the caller.
  await db.close();
});

test("a schema that can't read back what it saves is found out at once", async () => {
  const db = await scree(join(dir, "dates"), {
    bad: collection(z.object({ id: z.string(), at: z.date() })),
    good: collection(z.object({ id: z.string(), at: z.coerce.date() })),
  });
  await fails(db.bad.insert({ at: new Date() }), "invalid", "at");
  const { id, at } = await db.good.insert({ at: new Date() });
  expect((await db.good.get(id))?.at).toEqual(at);
  await db.close();
});

test("a write is all or nothing", async () => {
  await db.players.insertMany([
    { id: "a", ...will, coins: 30 },
    { id: "b", ...tenuka },
  ]);
  const pay = (coins: number) =>
    db.write((tx) => {
      tx.players.update("a", { coins: { $inc: -coins } }, { if: { coins: { $gte: coins } } });
      tx.players.update("b", { coins: { $inc: coins } });
    });
  const results = await Promise.allSettled([pay(20), pay(20), pay(10), pay(1)]);
  expect(results.map((r) => r.status)).toEqual(["fulfilled", "rejected", "fulfilled", "rejected"]);
  expect((await db.players.getMany(["a", "b"])).map((p) => p?.coins)).toEqual([0, 30]);

  // Unique values can change hands in one save.
  await db.write((tx) => {
    tx.players.update("a", { email: tenuka.email });
    tx.players.update("b", { email: will.email });
    const id = tx.players.insert({ email: "new@example.com", name: "New" });
    tx.matches.insert({ playerId: id, score: 3 });
  });
  expect((await db.players.get({ email: will.email }))?.id).toBe("b");
  const [match] = await db.matches.find();
  expect((await db.players.get(match!.playerId))?.name).toBe("New");

  await fails(
    db.write((async () => {}) as never),
    "invalid",
  );
});

test("many changes to one document at the same time all count", async () => {
  await db.players.insert({ id: "a", ...will });
  const some = async () => {
    for (let i = 0; i < 20; i++) await db.players.update("a", { coins: { $inc: 1 } });
  };
  await Promise.all(Array.from({ length: 50 }, some));
  expect((await db.players.get("a"))?.coins).toBe(1000);
});

test("nothing is built on a save that fails", async () => {
  await db.players.insert({ id: "a", ...will });
  const submit = native.submit;
  try {
    // The engine refuses a group with a key this long, so the next group fails.
    native.submit = (at, packed, indexes) => {
      native.submit = submit;
      submit(at, `+${"k".repeat(70_000)}\x1f1\x1e${packed}`, indexes);
    };
    const failing = Promise.allSettled([
      db.players.update("a", { coins: { $inc: 5 } }),
      db.players.insert({ id: "b", ...tenuka }),
    ]);
    await Promise.resolve();
    while (native.submit !== submit) await Promise.resolve(); // Until it is on its way.
    const after = Promise.all([
      db.players.update("a", { coins: { $inc: 1 } }),
      db.players.insert({ id: "c", ...tenuka }),
    ]);
    expect((await failing).map((r) => r.status)).toEqual(["rejected", "rejected"]);
    await after;
  } finally {
    native.submit = submit;
  }
  expect((await db.players.get("a"))?.coins).toBe(1);
  expect(await db.players.find({ coins: { $gte: 0 } }).count()).toBe(2);
  expect((await db.players.get({ email: tenuka.email }))?.id).toBe("c");
});

test("only one of many gets a unique value", async () => {
  const results = await Promise.allSettled(
    Array.from({ length: 50 }, async (_, i) => {
      await Bun.sleep(i % 5); // Some meet in one group, some while another is on its way.
      return db.players.insert({ ...will, name: `${i}` });
    }),
  );
  expect(results.filter((r) => r.status === "fulfilled")).toHaveLength(1);
  const [only, ...others] = await db.players.find();
  expect(others).toEqual([]);
  // It is free again once it is given up.
  await Promise.all([db.players.delete(only!.id), db.players.insert({ ...will, name: "next" })]);
  expect((await db.players.get({ email: will.email }))?.name).toBe("next");
});

test("new ids sort in the order they were made", async () => {
  const made = await Promise.all(Array.from({ length: 300 }, (_, i) => db.matches.insert({ playerId: "a", score: i })));
  expect(new Set(made.map((m) => m.id)).size).toBe(300);
  expect(await db.matches.find()).toEqual(made);
});

test("watching", async () => {
  const seen: Changed<z.infer<typeof Player>>[] = [];
  const stop = db.players.watch({ coins: { $gte: 10 } }, (c) => seen.push(c));
  await db.players.insert({ id: "a", ...will });
  await db.players.update("a", { coins: 10 });
  await db.players.update("a", { coins: 5 }); // It passed before.
  await db.players.update("a", { coins: 6 });
  await db.players.put({ id: "a", ...will, coins: 20 });
  await db.players.delete("a");
  stop();
  await db.players.insert({ id: "a", ...will, coins: 50 });
  expect(seen.map((c) => [c.type, c.id, c.doc?.coins])).toEqual([
    ["update", "a", 10],
    ["update", "a", 5],
    ["update", "a", 20],
    ["delete", "a", undefined],
  ]);
});

test("searches find what a plain loop finds", async () => {
  // Small ranges, so that values repeat. `x` has an index and `y` doesn't.
  const Thing = z.object({
    id: z.string(),
    x: z.union([z.number(), z.string(), z.boolean(), z.null()]).optional(),
    y: z.union([z.number(), z.string(), z.boolean(), z.null()]).optional(),
  });
  const path = join(dir, "things");
  const start = () => scree(path, { things: collection(Thing, { index: ["x"] }), other: collection(Thing) });
  let db = await start();
  let seed = 7;
  const random = (n: number) => {
    seed = (seed * 48271) % 2147483647;
    return seed % n;
  };
  const texts = ["", "a", "ab", "b", "\u0000", "a\u0000", "තේ", "🪨", "\uffff", '"\\'];
  const value = () =>
    [undefined, null, true, false, random(6) - 3, random(6) / 2, 1e21, texts[random(texts.length)]!][random(8)];
  // The order that Rust uses, written another way.
  const kind = (v: unknown) =>
    v === undefined ? 0 : v === null ? 1 : typeof v === "boolean" ? 2 : typeof v === "number" ? 3 : 4;
  const compare = (a: any, b: any) =>
    kind(a) - kind(b) || (kind(a) === 4 ? Buffer.compare(Buffer.from(a), Buffer.from(b)) : kind(a) < 2 ? 0 : a - b);
  const passes = (v: any, test: any): boolean =>
    typeof test !== "object" || test === null
      ? kind(v) === kind(test) && compare(v, test) === 0
      : Object.entries(test).every(([k, t]: [string, any]) => {
          if (k === "$in") return t.some((t: any) => passes(v, t));
          if (k === "$ne") return !passes(v, t);
          if (k === "$exists") return (v !== undefined) === t;
          const c = compare(v, t);
          return kind(v) === kind(t) && (k === "$gt" ? c > 0 : k === "$gte" ? c >= 0 : k === "$lt" ? c < 0 : c <= 0);
        });
  const present = () => value() ?? null;
  const someTest = (): any =>
    [
      () => present(),
      () => ({ $gt: present() }),
      () => ({ $gte: present(), $lt: present() }),
      () => ({ $lte: present() }),
      () => ({ $in: [present(), present(), present()] }),
      () => ({ $ne: present() }),
      () => ({ $exists: random(2) === 0 }),
      () => ({ $in: [] }),
    ][random(8)]!();

  const plain = new Map<string, Doc<z.infer<typeof Thing>>>();
  for (let round = 0; round < 6; round++) {
    const saves: Promise<unknown>[] = [];
    for (let i = 0; i < 150; i++) {
      const id = `t${random(200)}`;
      if (random(4) === 0) {
        plain.delete(id);
        saves.push(db.things.delete(id));
      } else {
        const doc = JSON.parse(JSON.stringify({ id, x: value(), y: value() }));
        plain.set(id, doc);
        saves.push(db.things.put(doc), db.other.put({ ...doc, id: `other${id}` }));
      }
    }
    await Promise.all(saves);
    if (round % 2 === 1) {
      await db.close();
      db = await start();
    }
    const { findNow } = native;
    for (let i = 0; i < 150; i++) {
      // Small searches have a quick way and the way that large ones take.
      native.findNow = i % 2 ? findNow : () => null;
      const where: any = {};
      if (random(3) > 0) where.x = someTest();
      if (random(3) === 0) where.y = someTest();
      const field = ([undefined, "x", "y"] as const)[random(3)];
      const down = random(2) === 0;
      const limit = random(2) === 0 ? random(12) : undefined;

      let expected = [...plain.values()].filter((d: any) => Object.keys(where).every((f) => passes(d[f], where[f])));
      expected.sort((a, b) => (field ? compare(a[field], b[field]) : 0) || (a.id < b.id ? -1 : 1));
      if (field && down) expected.reverse();
      if (limit !== undefined) expected = expected.slice(0, limit);

      let query = db.things.find(where);
      if (field) query = query.sort(down ? `-${field}` : field);
      if (limit !== undefined) query = query.limit(limit);
      const what = JSON.stringify({ where, field, down, limit });
      expect(`${what} ${JSON.stringify(await query)}`).toBe(`${what} ${JSON.stringify(expected)}`);
      expect(await query.count()).toBe(expected.length);
      expect(await query.first()).toEqual(expected[0] as never);
    }
    native.findNow = findNow;
  }
  await db.close();
});

test("an index is used", async () => {
  await db.players.insertMany(
    Array.from({ length: 1000 }, (_, i) => ({ email: `u${i}@example.com`, name: "x", coins: i })),
  );
  const { players } = db;
  const top = players.find().sort("-coins").limit(10);
  expect((await top).map((p) => p.coins)).toEqual([999, 998, 997, 996, 995, 994, 993, 992, 991, 990]);
  expect(await top.explain()).toMatchObject({ index: "coins", read: 10, returned: 10 });
  expect(await players.find({ coins: { $gte: 990 } }).explain()).toMatchObject({ index: "coins", read: 10 });
  expect(await players.find({ name: "x" }).explain()).toMatchObject({ index: null, read: 1000, returned: 1000 });
});

test("a search sees one moment, while saves go on", async () => {
  const count = 40;
  await db.players.insertMany(
    Array.from({ length: count }, (_, i) => ({ id: `p${i}`, email: `u${i}@example.com`, name: "x", coins: 100 })),
  );
  let going = true;
  const { findNow } = native;
  const pay = async (n: number) => {
    for (let i = n; going; i += 7) {
      const [a, b] = [`p${i % count}`, `p${(i * 3 + 1) % count}`];
      if (a === b) continue;
      await db.write((tx) => {
        tx.players.update(a, { coins: { $inc: -1 } });
        tx.players.update(b, { coins: { $inc: 1 } });
      });
    }
  };
  const payers = Array.from({ length: 10 }, (_, i) => pay(i));
  for (let i = 0; i < 200; i++) {
    native.findNow = i % 4 > 1 ? findNow : () => null;
    const found = await (i % 2 ? db.players.find() : db.players.find({ coins: { $gt: -1e9 } }).sort("coins"));
    expect(found).toHaveLength(count);
    expect(found.reduce((sum, p) => sum + p.coins, 0)).toBe(count * 100);
  }
  native.findNow = findNow;
  going = false;
  await Promise.all(payers);
});

test("the files stop growing when documents are only replaced", async () => {
  const name = "x".repeat(2000);
  const size = () => readdirSync(dir).reduce((sum, f) => sum + statSync(join(dir, f)).size, 0);
  for (let i = 0; i < 12_000; i += 200) {
    const docs = Array.from({ length: 200 }, (_, n) => ({ id: `p${n}`, email: `u${n}@example.com`, name, coins: i }));
    await Promise.all(docs.map((d) => db.players.put(d)));
  }
  // 24 MB went in, and 0.4 MB of it is still there.
  for (let i = 0; i < 100 && size() > 21e6; i++) await Bun.sleep(50);
  await reopen();
  expect(size()).toBeLessThan(21e6);
  expect(await db.players.find({ coins: 11_800 }).count()).toBe(200);
}, 20_000);

test("old documents get new fields, new names and new indexes", async () => {
  const path = join(dir, "old");
  const Old = z.object({ id: z.string(), username: z.string() });
  const old = await scree(path, { users: collection(Old) });
  await old.users.insertMany(Array.from({ length: 500 }, (_, i) => ({ id: `u${1000 + i}`, username: `n${i}` })));
  await old.close();

  // Without a default, opening says what is missing.
  const Strict = Old.extend({ country: z.string() });
  await fails(scree(path, { users: collection(Strict) }), "invalid", "country");

  const New = z.object({
    id: z.string(),
    name: z.string(),
    country: z.string().default("LK"),
    level: z.number().default(1),
  });
  const start = () =>
    scree(path, {
      users: collection(New, {
        unique: ["name"],
        index: ["country"],
        upgrade: (old) => ({ ...old, name: old.name ?? old.username }),
      }),
    });
  let db = await start();
  expect(await db.users.get("u1007")).toEqual({ id: "u1007", name: "n7", country: "LK", level: 1 });
  expect((await db.users.get({ name: "n7" }))?.id).toBe("u1007");
  expect(await db.users.find({ country: "LK", level: 1 }).count()).toBe(500);
  await db.users.update("u1007", { country: "AU", name: "seven" });
  expect(await db.users.find({ country: "LK" }).count()).toBe(499);
  expect(await db.users.find({ country: "AU" })).toEqual([{ id: "u1007", name: "seven", country: "AU", level: 1 }]);
  await fails(db.users.insert({ name: "n8" }), "unique", "name");
  await db.users.insert({ name: "n7" });
  await db.close();
  db = await start();
  expect(await db.users.find({ country: "LK" }).count()).toBe(500);
  await db.close();

  // Only a default: Rust asks for it the first time it needs it.
  const Leveled = z.object({ id: z.string(), rank: z.number().default(4), note: z.string().optional() });
  const last = await scree(path, { users: collection(Leveled, { index: ["rank"] }) });
  expect(await last.users.find({ rank: 4, note: { $exists: false } }).count()).toBe(501);
  await last.close();
});

test("a unique field that isn't unique stops the opening", async () => {
  await db.matches.insertMany([
    { id: "a", playerId: "p", score: 1 },
    { id: "b", playerId: "p", score: 1 },
  ]);
  await db.close();
  await fails(scree(dir, { matches: collection(Match, { unique: ["score"] }) }), "unique", "score");
  db = await open(); // And lets go of the folder.
  expect(await db.matches.find({ playerId: "p" }).count()).toBe(2);
});

test("a killed app loses nothing it was told is saved", async () => {
  const path = join(dir, "killed");
  const code = `
    const { scree, collection } = await import(${JSON.stringify(join(import.meta.dir, "scree.ts"))});
    const { z } = await import("zod");
    const N = z.object({ id: z.string(), n: z.number() });
    const db = await scree(${JSON.stringify(path)}, { a: collection(N), b: collection(N, { unique: ["n"] }) });
    let n = await db.a.find().count();
    const go = async () => {
      for (;;) {
        const id = String(n++);
        await db.write((tx) => { tx.a.insert({ id, n: +id }); tx.b.insert({ id, n: +id }); });
        console.log(id);
      }
    };
    for (let i = 0; i < 20; i++) go();
  `;
  const N = z.object({ id: z.string(), n: z.number() });
  let told = 0;
  for (let round = 0; round < 5; round++) {
    const p = Bun.spawn([process.execPath, "-e", code], { stdout: "pipe", cwd: import.meta.dir });
    setTimeout(() => p.kill("SIGKILL"), 250 + round * 37);
    const lines = (await new Response(p.stdout).text()).split("\n").slice(0, -1);
    await p.exited;
    const opening = scree(path, { a: collection(N), b: collection(N, { unique: ["n"] }) });
    const db = await opening.catch((e) => {
      // A save that was cut short was never confirmed, but scree does stop for it.
      if (e.code === "corrupt" && e.message.includes("cut short")) return undefined;
      throw e;
    });
    if (!db) break;
    const a = await db.a.find();
    expect(await db.b.find()).toEqual(a);
    const ids = new Set(a.map((d) => d.id));
    for (const id of lines) expect(ids.has(id)).toBe(true);
    told += lines.length;
    await db.close();
  }
  expect(told).toBeGreaterThan(0);
}, 20_000);

// The editor catches these. `bunx tsc` checks that it does.
() => {
  // @ts-expect-error there is no such field
  db.players.find({ coin: 3 });
  // @ts-expect-error text isn't a number
  db.players.update("a", { coins: "5" });
  // @ts-expect-error text can't be counted up
  db.players.update("a", { name: { $inc: 1 } });
  // @ts-expect-error an id stays
  db.players.update("a", { id: "b" });
  // @ts-expect-error there is no such field inside address
  db.players.update("a", { "address.street": "x" });
  // @ts-expect-error documents are read-only
  db.players.get("a").then((p) => (p!.coins = 5));
  // @ts-expect-error all the way down
  db.players.get("a").then((p) => p!.tags.push("x"));
  // @ts-expect-error a write can't wait
  db.write(async () => {});
  // @ts-expect-error there is no such field to sort by
  db.players.find().sort("-coinz");
  // @ts-expect-error email is missing
  db.players.insert({ name: "x" });
  // @ts-expect-error a list has no order
  collection(Player, { index: ["tags"] });
};

test("a search that is asked again and again never misses a confirmed save", async () => {
  const { players } = db;
  const all = new Map<string, number>();
  const newest = () => players.find().sort("-coins").limit(5);
  for (let i = 0; i < 300; i++) {
    const id = `p${i % 40}`;
    // Asked while the save is on its way, so an old answer could be kept by mistake.
    const saves: PromiseLike<unknown>[] = [
      i % 7 === 3
        ? players.delete(id).then(() => all.delete(id))
        : players.put({ id, email: `${id}@example.com`, name: id, coins: i }).then(() => all.set(id, i)),
    ];
    if (i % 3 > 0) saves.push(newest());
    await Promise.all(saves);
    for (let again = 0; again < 3; again++) {
      const coins = [...all.values()].sort((a, b) => b - a);
      expect((await newest()).map((p) => p.coins)).toEqual(coins.slice(0, 5));
      expect(await players.find({ coins: { $gt: 100 } }).count()).toBe(coins.filter((c) => c > 100).length);
    }
  }
  const mine = await newest();
  mine.length = 0;
  expect(await newest()).toHaveLength(5);
});

test("after a reopen, every id and unique value is still taken", async () => {
  const odd = ['a"b', "a\\b", "තේ", "é", "\u007f", "~"];
  const ids = [...odd, ...Array.from({ length: 3000 }, (_, i) => `id${i}`)];
  const codes = collection(z.object({ id: z.string(), code: z.union([z.string(), z.number()]) }), { unique: ["code"] });
  const path = join(dir, "codes");
  let codesDb = await scree(path, { codes });
  await codesDb.codes.insertMany(ids.map((id, i) => ({ id, code: i % 3 ? `${id}\n` : i / 7 })));
  await codesDb.close();
  codesDb = await scree(path, { codes });
  try {
    for (const [i, id] of ids.entries()) {
      await fails(codesDb.codes.insert({ id, code: "new" }), "unique", "id");
      await fails(codesDb.codes.insert({ id: "new", code: i % 3 ? `${id}\n` : i / 7 }), "unique", "code");
    }
  } finally {
    await codesDb.close();
  }
});

test("a slow search that a save overtook isn't remembered", async () => {
  const { players } = db;
  const same = () => players.find({ name: "Same" });
  await players.insertMany(
    Array.from({ length: 200 }, (_, i) => ({ id: `${i}`, email: `${i}@example.com`, name: "Same" })),
  );
  const { find } = native;
  const saved = Promise.withResolvers<void>();
  native.find = async (...query) => {
    const found = await find(...query);
    await saved.promise;
    return found;
  };
  try {
    // The second one is a repeat, so it would be kept.
    const early = [same().then((d) => d.length), same().then((d) => d.length)];
    await Bun.sleep(50);
    await players.insert({ email: "new@example.com", name: "Same" });
    saved.resolve();
    expect(await Promise.all(early)).toEqual([200, 200]);
    // Twice, because only a repeat looks at what was kept.
    for (let i = 0; i < 2; i++) expect(await same()).toHaveLength(201);
  } finally {
    native.find = find;
  }
});
