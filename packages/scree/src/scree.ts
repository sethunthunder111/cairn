// The typed collections.
//
// Everything a save depends on is read and checked in one go, without waiting in
// between, so no other save can slip in. If one of those documents is still on its
// way to the disk, the save waits for that first and then looks again. So nothing
// is ever built on a save that may still fail.

import { Filter } from "./filter";
import { type Condition, fromNative, native, type Problem, ScreeError } from "./native";
import { type Durability, freeze, type Group, Store } from "./store";
import type {
  Changed,
  Collection,
  CollectionOptions,
  Database,
  Defined,
  Doc,
  OptionsFor,
  Query,
  Schema,
} from "./types";
import { check, copy, type Fields, newId, patched } from "./values";

export { type Code, ScreeError } from "./native";
export type { Changed, Collection, Database, Doc, Patch, Query, Schema, Where } from "./types";

export interface Options {
  /**
   * `"safe"`, the default: a save is confirmed once it is on disk.
   * `"fast"`: at once, and a power cut can lose about the last fifth of a second.
   */
  durability?: "safe" | "fast";
  /** How much JSON text's worth of documents is kept ready. 64 MiB by default. */
  cacheBytes?: number;
}

/** A schema with an `id`, and what to know about its documents. */
export function collection<S extends Schema<any, { id: string }>>(schema: S, options: OptionsFor<S> = {}): Defined<S> {
  return { schema, options };
}

/** Opens the folder, or makes it. */
export async function scree<const C extends Record<string, Defined<any>>>(
  path: string,
  collections: C,
  { durability = "safe", cacheBytes }: Options = {},
): Promise<Database<C>> {
  for (const name in collections) {
    if (!/^[A-Za-z][A-Za-z0-9_]*$/.test(name) || name === "write" || name === "close" || name === "then") {
      throw new ScreeError("invalid", `a collection can't be named ${name}`, { collection: name });
    }
  }
  const mode: Durability = { safe: "batch", fast: "relaxed" }[durability] as Durability;
  if (mode === undefined) throw new ScreeError("invalid", "durability is safe or fast");
  const store = await Store.open(path, mode, cacheBytes);
  const saver = new Saver(store);
  const db: Record<PropertyKey, unknown> = {
    write: (list: (tx: unknown) => unknown) => write(saver, all, list),
    close: () => store.close(),
    [Symbol.asyncDispose]: () => store.close(),
  };
  const all: Info[] = [];
  try {
    for (const [name, { schema, options }] of Object.entries(collections)) {
      const info = new Info(store, name, schema, options);
      await info.prepare();
      all.push(info);
      db[name] = calls(saver, info);
    }
    const { words, room } = await store.read(() => native.takeFilter(store.db));
    saver.known = new Filter(words, room);
    for (const info of all) for (const name of info.defaultNames) saver.known.add(name);
  } catch (e) {
    await store.close();
    throw fromNative(e);
  }
  return db as Database<C>;
}

/** Lets everything else have a turn. */
const pause = () => new Promise<void>((resolve) => setImmediate(resolve));
/** How many documents are handled between pauses. */
const SOME = 200;

/** A field's name as it stands in JSON, without the quotes. */
const inJson = (field: string) => JSON.stringify(field).slice(1, -1);

/** One collection: its schema, its indexes and its number in Rust. */
class Info {
  readonly number: number;
  readonly prefix: string;
  readonly indexes: { field: string; unique: boolean }[];
  /** Unique values that old documents have only by default. */
  readonly defaultNames: string[] = [];
  /** Goes up with every save that was confirmed. */
  changes = 0;
  readonly watchers = new Set<{ conditions: Condition[]; changed: (c: Changed<any>) => void }>();

  constructor(
    readonly store: Store,
    readonly name: string,
    readonly schema: Schema,
    readonly options: CollectionOptions<any>,
  ) {
    const { unique = [], index = [] } = options;
    const fields = new Set<string>([...unique, ...index]);
    this.indexes = [...fields].map((field) => ({ field, unique: unique.includes(field as never) }));
    this.prefix = `${name}/`;
    this.number = native.addCollection(
      store.db,
      name,
      this.indexes.map((i) => ({ ...i, field: inJson(i.field) })),
    );
  }

  /** Fills the indexes, and finds out early if old documents don't fit the schema. */
  async prepare() {
    const { store, number, name } = this;
    const { upgrade } = this.options;
    const list = await store.read(() => native.list(store.db, number));
    for (let from = 0; ; from += SOME) {
      const page = JSON.parse(await store.read(() => native.readList(store.db, list, from, upgrade ? SOME : 1)));
      for (const old of page) {
        let now: string;
        try {
          now = JSON.stringify(copy(this.fix(old)));
        } catch (e) {
          if (!(e instanceof ScreeError)) throw e;
          const { field, id } = e;
          throw new ScreeError("invalid", `${e.message}. Give a new field a default, or use upgrade`, {
            collection: name,
            field,
            id,
          });
        }
        if (upgrade && now !== JSON.stringify(old)) native.setUpgraded(store.db, number, old.id, now);
      }
      if (!upgrade || page.length === 0) break;
    }
    for (;;) {
      const problem = await store.read(() => native.build(store.db, number));
      if (problem.field === undefined) return;
      if (problem.ids) {
        const field = JSON.parse(`"${problem.field}"`);
        const [a, b] = problem.ids;
        throw new ScreeError("unique", `${name} ${a} and ${b} have the same ${field}`, {
          collection: name,
          field,
          id: b,
        });
      }
      this.learn(problem);
    }
  }

  /** What is on disk, as the schema wants it now. */
  readonly fix = (old: unknown): Fields => {
    const { upgrade } = this.options;
    const id = (old as Fields).id as string;
    try {
      const doc = check(this.schema, upgrade ? upgrade(old) : old, this.name, () => `${this.name} ${id}`);
      if (doc.id !== id) throw new ScreeError("invalid", `reading ${this.name} ${id} changed its id`);
      return doc;
    } catch (e) {
      if (!(e instanceof ScreeError)) throw e;
      throw new ScreeError(e.code, e.message, { collection: this.name, field: e.field, id });
    }
  };

  /** Tells Rust what documents without this field have in it. */
  learn({ field, sample }: Problem) {
    const value = this.fix(JSON.parse(sample!))[JSON.parse(`"${field}"`)];
    const text = value === undefined ? undefined : json(value);
    native.setDefault(this.store.db, this.number, field!, text);
    const i = this.indexes.findIndex((x) => x.unique && inJson(x.field) === field);
    if (i >= 0 && text !== undefined) this.defaultNames.push(uniqueKey(this, i, text));
  }

  key(id: unknown): string {
    // The engine's own limit is larger. Longer ones are a mistake, or an attack.
    if (typeof id !== "string" || id === "" || id.length > 1000 || /[\x00-\x1f]/.test(id)) {
      const why = "an id is 1 to 1,000 characters of text, without control characters";
      throw new ScreeError("invalid", why, { collection: this.name, field: "id" });
    }
    return this.prefix + id;
  }

  /** The document that is on disk. */
  read(key: string): Fields | undefined {
    return this.store.getDoc(key, this.fix as (old: unknown) => unknown) as Fields | undefined;
  }

  checked(doc: Fields): Fields {
    const out = copy(check(this.schema, doc, this.name, () => `a document for ${this.name}`));
    // A schema can turn a value into something that it won't take back, and then
    // the document could be saved but never read. Trying that each time would cost
    // more than the check itself, so only if a value changed its type, or once.
    let sure = this.#readable;
    for (const field in out) if (typeof out[field] !== typeof doc[field] && field in doc) sure = false;
    if (!sure) {
      try {
        this.fix(JSON.parse(JSON.stringify(out)));
      } catch (e) {
        if (!(e instanceof ScreeError)) throw e;
        const why = `${this.name} can't read back what it saves (${e.message}). For a date, use z.coerce.date()`;
        throw new ScreeError("invalid", why, { collection: this.name, field: e.field });
      }
      this.#readable = true;
    }
    return out;
  }
  #readable = false;
}

const json = (value: unknown) => JSON.stringify(copy(value));

type Step = { info: Info; key: string; id: string; if?: Condition[] } & (
  | { do: "insert" | "put"; doc: Fields }
  | { do: "update"; patch: Fields }
  | { do: "delete" }
);

/** A document that a save touches. */
type Touched = {
  info: Info;
  key: string;
  id: string;
  before: Fields | undefined;
  now: Fields | undefined;
  /** The indexed values of `before` and `now` as JSON, in the order of the indexes. */
  old: string[];
  next: string[];
};

class Busy {
  constructor(readonly group: Group) {}
}

/** What a group that isn't confirmed yet has made. */
type Made = {
  group: Group;
  /** Documents by key, and by `uniqueKey` the id that has the value now, or `null`. */
  values: Map<string, unknown>;
  touched: Touched[];
};

class Saver {
  #unconfirmed: Made[] = [];
  /** Every key and unique value there is, and some there are not. */
  known!: Filter;

  constructor(readonly store: Store) {
    store.answered = (group, saved) => {
      if (this.#unconfirmed[0]?.group !== group) return;
      const { touched } = this.#unconfirmed.shift()!;
      for (const t of touched) {
        t.info.changes++;
        if (saved && t.info.watchers.size > 0) tell(t);
      }
    };
  }

  /**
   * Does all of the steps or none, and then hands the documents they touched to
   * `result`. Written without `async`, because each of those costs a promise more.
   */
  save<T>(steps: Step[], result: (touched: Touched[]) => T): Promise<T> {
    try {
      const touched = this.#work(steps);
      const group = this.#queue(touched);
      return group ? group.done.promise.then(() => result(touched)) : Promise.resolve(result(touched));
    } catch (e) {
      if (!(e instanceof Busy)) return Promise.reject(e);
      const again = () => this.save(steps, result);
      return e.group.done.promise.then(again, again);
    }
  }

  /** What an unconfirmed save made of it. Throws `Busy` if that can't be built on. */
  #ahead(name: string): Made | undefined {
    for (const made of this.#unconfirmed) {
      if (!made.values.has(name)) continue;
      // What goes to the disk together with us succeeds or fails together with us.
      if (made.group === this.store.next) return made;
      throw new Busy(made.group);
    }
  }

  #work(steps: Step[]): Touched[] {
    const touched: Touched[] = [];
    // Most saves are one step, and need no table.
    const byKey = steps.length > 1 ? new Map<string, Touched>() : undefined;
    for (const step of steps) {
      const { info, id, key } = step;
      let t = byKey?.get(key);
      if (t === undefined) {
        let before: Fields | undefined;
        if (!this.known.isNew(key)) {
          const ahead = this.#ahead(key);
          before = (ahead ? ahead.values.get(key) : info.read(key)) as Fields | undefined;
        }
        t = { info, key, id, before, now: before, old: [], next: [] };
        touched.push(t);
        byKey?.set(key, t);
      }
      if (step.do === "update" && t.now === undefined) {
        throw new ScreeError("not_found", `there is no ${info.name} ${id}`, { collection: info.name, id });
      }
      if (step.if && !native.matches(JSON.stringify(t.now), step.if)) {
        throw new ScreeError("conflict", `${info.name} ${id} doesn't pass the if`, { collection: info.name, id });
      }
      if (step.do === "insert" && t.now !== undefined) {
        const about = { collection: info.name, id, field: "id" };
        throw new ScreeError("unique", `there already is a ${info.name} ${id}`, about);
      }
      if (step.do === "delete") t.now = undefined;
      else if (step.do === "update") t.now = info.checked(patched(t.now!, step.patch));
      else t.now = step.doc;
    }
    for (const t of touched) {
      for (const { field } of t.info.indexes) {
        if (t.before) t.old.push(indexed(t.before[field]));
        if (t.now) t.next.push(indexed(t.now[field]));
      }
    }
    this.#checkUnique(touched, byKey);
    return touched;
  }

  #checkUnique(touched: Touched[], byKey: Map<string, Touched> | undefined) {
    const taken = byKey && new Set<string>();
    for (const { info, id, old, next } of touched) {
      for (let i = 0; i < next.length; i++) {
        const text = next[i]!;
        const { field, unique } = info.indexes[i]!;
        if (!unique || text === "" || text === "null") continue;
        const name = uniqueKey(info, i, text);
        const twice = taken?.has(name);
        taken?.add(name);
        if (!twice && (old[i] === text || this.known.isNew(name))) continue;
        const ahead = this.#ahead(name);
        const owner = ahead ? (ahead.values.get(name) as string | null) : native.first(info.store.db, info.number, i, text);
        // The owner may be giving it up in this same save.
        const leaving = owner !== null && byKey?.get(info.prefix + owner);
        const free = owner === null || owner === id || (leaving && leaving.next[i] !== text);
        if (twice || !free) {
          const about = { collection: info.name, field, id };
          throw new ScreeError("unique", `another document in ${info.name} has this ${field}`, about);
        }
      }
    }
  }

  #queue(touched: Touched[]): Group | undefined {
    const changes: [string, string | undefined][] = [];
    const freed: string[] = [];
    const names: string[] = [];
    const values: unknown[] = [];
    let indexes = "";
    for (const { info, key, id, before, now, old, next } of touched) {
      if (now === before) continue;
      changes.push([key, now && JSON.stringify(now)]);
      names.push(key);
      values.push(now);
      if (info.options.upgrade) indexes += `~${info.number}\x1f${id}\x1e`;
      for (let i = 0; i < info.indexes.length; i++) {
        const [was, is] = [old[i], next[i]];
        if (was === is) continue;
        const { unique } = info.indexes[i]!;
        const at = `${info.number}\x1f${i}\x1f${id}\x1f`;
        if (was !== undefined) {
          indexes += `-${at}${was}\x1e`;
          if (unique) freed.push(uniqueKey(info, i, was));
        }
        if (is !== undefined) {
          indexes += `+${at}${is}\x1e`;
          if (unique) {
            names.push(uniqueKey(info, i, is));
            values.push(id);
          }
        }
      }
    }
    if (changes.length === 0) return;
    const group = this.store.add(changes, indexes);
    let made = this.#unconfirmed.at(-1);
    if (made?.group !== group) {
      made = { group, values: new Map(), touched: [] };
      this.#unconfirmed.push(made);
    }
    // First, because another document in this save may have taken the value.
    for (const name of freed) made.values.set(name, null);
    for (let i = 0; i < names.length; i++) {
      this.known.add(names[i]!);
      made.values.set(names[i]!, values[i]);
    }
    for (const t of touched) if (t.now !== t.before) made.touched.push(t);
    return group;
  }
}

/** A field that isn't there has an entry too, or sorting by it would miss documents. */
const indexed = (value: unknown) => (value === undefined ? "" : JSON.stringify(value));
/** Can't be a document's key, because those have no control characters. */
const uniqueKey = (info: Info, index: number, text: string) => `${info.number}\x1f${index}\x1f${text}`;

function tell({ info, id, before, now }: Touched) {
  const type = now === undefined ? "delete" : before === undefined ? "insert" : "update";
  const texts = [before, now].filter((d) => d !== undefined).map((d) => JSON.stringify(d));
  for (const w of info.watchers) {
    if (!texts.some((text) => native.matches(text, w.conditions))) continue;
    // By itself, so that an error in there doesn't reach the save.
    queueMicrotask(() => info.watchers.has(w) && w.changed({ type, id, doc: now && freeze(now) }));
  }
}

/** Reads what the caller asks for into steps. */
const steps = {
  insert(info: Info, doc: Fields): Step {
    const made = info.checked({ ...doc, id: doc.id ?? newId() });
    return { info, key: info.key(made.id), id: made.id as string, do: "insert", doc: made };
  },
  put(info: Info, doc: Fields): Step {
    const made = info.checked(doc);
    return { info, key: info.key(made.id), id: made.id as string, do: "put", doc: made };
  },
  update(info: Info, id: string, patch: Fields, options?: { if?: Fields }): Step {
    return { info, key: info.key(id), id, do: "update", patch, if: options?.if && conditions(info, options.if) };
  },
  delete(info: Info, id: string): Step {
    return { info, key: info.key(id), id, do: "delete" };
  },
};

function calls(saver: Saver, info: Info): Collection<any, any> {
  const { store } = info;
  const now = (touched: Touched[]) => touched[0]!.now as Doc<any>;
  const save = <T>(step: () => Step, result: (touched: Touched[]) => T): Promise<T> => {
    let ready: Step;
    try {
      ready = step();
    } catch (e) {
      return Promise.reject(e);
    }
    return saver.save([ready], result);
  };
  return {
    async get(by: string | Fields) {
      if (typeof by === "string") return info.read(info.key(by));
      const [[field, value] = [], ...more] = Object.entries(by);
      const i = info.indexes.findIndex((x) => x.field === field && x.unique);
      if (i < 0 || more.length > 0 || value === undefined || value === null) {
        throw new ScreeError("invalid", "get takes an id, or one unique field and its value", {
          collection: info.name,
          field,
        });
      }
      const id = store.now(() => native.first(store.db, info.number, i, json(value)));
      return id === null ? undefined : info.read(info.key(id));
    },
    async getMany(ids) {
      const docs: (Fields | undefined)[] = [];
      for (const id of ids) {
        docs.push(info.read(info.key(id)));
        if (docs.length % SOME === 0) await pause();
      }
      return docs;
    },
    insert: (doc) => save(() => steps.insert(info, doc), now),
    async insertMany(docs) {
      const all: Step[] = [];
      for (const doc of docs) {
        all.push(steps.insert(info, doc));
        if (all.length % SOME === 0) await pause();
      }
      // Each is another document, or it would have failed.
      return saver.save(all, (touched) => touched.map((t) => t.now as Doc<any>));
    },
    put: (doc) => save(() => steps.put(info, doc), now),
    update: (id, patch, options) => save(() => steps.update(info, id, patch, options), now),
    delete: (id) => save(() => steps.delete(info, id), (touched) => touched[0]!.before !== undefined),
    find: (where = {}) => new Search(info, conditions(info, where)),
    watch(where, changed) {
      const w = { conditions: conditions(info, where), changed };
      info.watchers.add(w);
      return () => void info.watchers.delete(w);
    },
  };
}

async function write(saver: Saver, all: Info[], list: (tx: unknown) => unknown): Promise<void> {
  const todo: Step[] = [];
  const tx = Object.fromEntries(
    all.map((info) => [
      info.name,
      {
        insert(doc: Fields) {
          const step = steps.insert(info, doc);
          todo.push(step);
          return step.id;
        },
        put: (doc: Fields) => void todo.push(steps.put(info, doc)),
        update: (id: string, patch: Fields, options?: { if?: Fields }) =>
          void todo.push(steps.update(info, id, patch, options)),
        delete: (id: string) => void todo.push(steps.delete(info, id)),
      },
    ]),
  );
  if (list(tx) !== undefined) {
    throw new ScreeError("invalid", "the function for db.write can't return anything, so it can't be async either");
  }
  await saver.save(todo, () => {});
}

/** Checks a `where` and writes it the way Rust takes it. */
function conditions(info: Info, where: Fields): Condition[] {
  const out: Condition[] = [];
  for (const [name, test] of Object.entries(where)) {
    const field = inJson(name);
    const wrong = (why: string) =>
      new ScreeError("invalid", `${name}: ${why}`, { collection: info.name, field: name });
    const value = (v: unknown) => {
      // Leaving it out would find everything, which is never what was meant.
      if (v === undefined) throw wrong("undefined isn't a value to look for. Use { $exists: false }");
      if (typeof v === "object" && v !== null && !(v instanceof Date)) throw wrong("only plain values can be compared");
      return json(v);
    };
    if (typeof test !== "object" || test === null || test instanceof Date) {
      out.push({ field, test: "$in", values: [value(test)] });
      continue;
    }
    const tests = Object.entries(test);
    if (tests.length === 0) throw wrong("there is no test in it");
    for (const [kind, v] of tests) {
      if (kind === "$eq") out.push({ field, test: "$in", values: [value(v)] });
      else if (kind === "$in") {
        if (!Array.isArray(v)) throw wrong("$in takes a list");
        out.push({ field, test: kind, values: v.map(value) });
      } else if (kind === "$exists") {
        if (typeof v !== "boolean") throw wrong("$exists takes true or false");
        out.push({ field, test: kind, values: [String(v)] });
      } else if (["$ne", "$gt", "$gte", "$lt", "$lte"].includes(kind)) {
        out.push({ field, test: kind, values: [value(v)] });
      } else throw wrong(`there is no ${kind}`);
    }
  }
  return out;
}

class Search implements Query<any> {
  #info: Info;
  #conditions: Condition[];
  #sort: string | undefined;
  #down = false;
  #limit: number | undefined;

  constructor(info: Info, conditions: Condition[]) {
    this.#info = info;
    this.#conditions = conditions;
  }

  #with(change: (copy: Search) => void): Search {
    const next = new Search(this.#info, this.#conditions);
    next.#sort = this.#sort;
    next.#down = this.#down;
    next.#limit = this.#limit;
    change(next);
    return next;
  }

  sort(key: string) {
    return this.#with((s) => {
      s.#down = key.startsWith("-");
      s.#sort = s.#down ? key.slice(1) : key;
    });
  }

  limit(count: number) {
    if (!Number.isInteger(count) || count < 0 || count > 0xffffffff) {
      throw new ScreeError("invalid", "a limit is a whole number from 0");
    }
    return this.#with((s) => {
      s.#limit = count;
    });
  }

  async #run(count: boolean) {
    const { store, number } = this.#info;
    const query = {
      collection: number,
      conditions: this.#conditions,
      sort: this.#sort === undefined ? undefined : inJson(this.#sort),
      down: this.#down,
      limit: this.#limit,
      count,
    };
    for (;;) {
      const found = store.now(() => native.findNow(store.db, query)) ?? (await store.read(() => native.find(store.db, query)));
      if (!found.problem) return found;
      this.#info.learn(found.problem);
    }
  }

  /** The same for the same search. No document's key has a control character. */
  #name(what: string) {
    const tests = this.#conditions.length === 0 ? "" : JSON.stringify(this.#conditions);
    return `\x1f${what}${this.#info.number}\x1f${this.#down ? "-" : ""}${inJson(this.#sort ?? "")}\x1f${this.#limit ?? ""}\x1f${tests}`;
  }

  async #docs(): Promise<Doc<any>[]> {
    const { store, fix, changes } = this.#info;
    const name = this.#name("docs");
    const again = store.answers.again(name, changes);
    const kept = again && store.answers.get<Doc<any>[]>(name, changes);
    if (kept) return kept.slice();
    const { pages } = await this.#run(false);
    const docs: Doc<any>[] = [];
    let size = 0;
    for (const [i, page] of pages.entries()) {
      if (i > 0) await pause();
      for (const old of JSON.parse(page)) docs.push(fix(old));
      size += page.length;
    }
    if (!again) return docs;
    // Under the old number, so that a save confirmed meanwhile makes it useless.
    store.answers.keep(name, changes, docs, size);
    return docs.slice();
  }

  // biome-ignore lint/suspicious/noThenProperty: a query can be awaited.
  then<A = Doc<any>[], B = never>(
    done?: ((docs: Doc<any>[]) => A | PromiseLike<A>) | null,
    failed?: ((e: unknown) => B | PromiseLike<B>) | null,
  ): Promise<A | B> {
    return this.#docs().then(done, failed);
  }

  async first() {
    return (await this.limit(Math.min(this.#limit ?? 1, 1)).#docs())[0];
  }

  async count() {
    const { store, changes } = this.#info;
    const name = this.#name("count");
    const again = store.answers.again(name, changes);
    const kept = again ? store.answers.get<number>(name, changes) : undefined;
    if (kept !== undefined) return kept;
    const { count } = await this.#run(true);
    if (again) store.answers.keep(name, changes, count, 0);
    return count;
  }

  async explain() {
    const start = performance.now();
    const found = await this.#run(false);
    const index = found.index === undefined ? null : this.#info.indexes[found.index]!.field;
    return { index, read: found.read, returned: found.count, ms: performance.now() - start };
  }
}
