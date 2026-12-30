// Keys and texts in and out, plus a cache of parsed documents. The collections
// in `scree.ts` go on top of this.

import { type Db, fromNative, native, ScreeError } from "./native";

export type Durability = "strict" | "batch" | "relaxed";
/** `undefined` deletes the key. */
export type Change = [key: string, json: string | undefined];

/** Saves that go to the engine together, and succeed or fail together. */
export class Group {
  packed = "";
  /** What the saves do to the indexes (see `submit` in Rust). */
  indexes = "";
  keys: string[] = [];
  done = Promise.withResolvers<void>();
}

/** Packed text beyond this goes to the engine at once. */
const CHUNK = 32 << 10;
/** How many keys that were read once are remembered. */
const SEEN = 1 << 17;
const CONTROL = /[\x00-\x1f]/;

export class Store {
  db: Db = -1;
  /** What is still collecting saves. It goes to the engine at the end of this turn. */
  next: Group | undefined;
  /** Called when a group's outcome is known, before anyone who waits for it hears. */
  answered: ((group: Group, saved: boolean) => void) | undefined;
  /** Groups handed to the engine. It answers them in order. */
  #sent: Group[] = [];
  /** Keeps the process running while a save isn't confirmed, and only then. */
  #alive = setInterval(() => {}, 2 ** 30).unref();
  /** Reads on other threads. */
  #reads = new Set<Promise<unknown>>();
  #closing = false;
  #cache: Cache;
  readonly answers: Answers;
  private constructor(cacheBytes: number) {
    this.#cache = new Cache(cacheBytes * 0.75);
    this.answers = new Answers(cacheBytes * 0.25);
  }

  /** `cacheBytes` counts JSON text; the parsed documents take a few times that. */
  static async open(path: string, durability: Durability = "batch", cacheBytes = 64 << 20): Promise<Store> {
    const store = new Store(cacheBytes);
    try {
      store.db = await native.open(path, durability, (error) => store.#answered(error));
    } catch (e) {
      clearInterval(store.#alive);
      throw fromNative(e);
    }
    return store;
  }

  #answered(error?: string | null) {
    const group = this.#sent.shift()!;
    if (this.#sent.length === 0) this.#alive.unref();
    // Again, because someone may have read the old document while this was on its way.
    this.#forget(group);
    this.answered?.(group, error == null);
    if (error == null) group.done.resolve();
    else group.done.reject(fromNative(error));
  }

  /** Resolves once the save is as safe as the durability mode promises. */
  async save(changes: Change[]): Promise<void> {
    await this.add(changes).done.promise;
  }

  /** Whoever calls this has to wait for the group, or its failure goes unseen. */
  add(changes: Change[], indexes = ""): Group {
    if (this.#closing) throw new ScreeError("closed", "the database is closed");
    let packed = "";
    for (const [key, json] of changes) {
      if (CONTROL.test(key)) throw new ScreeError("invalid", "a key can't have control characters");
      packed += json === undefined ? `-${key}\x1e` : `+${key}\x1f${json}\x1e`;
    }
    let group = this.next;
    if (group === undefined) {
      group = this.next = new Group();
      queueMicrotask(this.#send);
    }
    group.packed += `${packed}\x1d`;
    group.indexes += indexes;
    for (const [key] of changes) group.keys.push(key);
    // Everything saved in the same turn goes over in one call, or a few when it
    // is a lot, so that the engine can start on the first while we pack the rest.
    if (group.packed.length > CHUNK) this.#send();
    return group;
  }

  #send = () => {
    const group = this.next;
    if (group === undefined) return;
    this.next = undefined;
    this.#forget(group);
    native.submit(this.db, group.packed, group.indexes);
    if (this.#sent.push(group) === 1) this.#alive.ref();
    group.packed = group.indexes = "";
  };

  #forget(group: Group) {
    if (this.#cache.empty) return;
    for (const key of group.keys) this.#cache.delete(key);
  }

  /**
   * The parsed document, as `fix` makes it. Treat it as read-only: from the second
   * read on, everyone who asks gets the same frozen one.
   */
  getDoc(key: string, fix: (doc: unknown) => unknown = (doc) => doc): unknown {
    const hit = this.#cache.get(key);
    if (hit !== undefined) return hit;
    const json = this.get(key);
    if (json === undefined) return undefined;
    const doc = fix(JSON.parse(json));
    // Freezing costs more than reading, so a document has to be asked for twice.
    if (this.#cache.wants(key)) this.#cache.set(key, freeze(doc), json.length);
    return doc;
  }

  get(key: string): string | undefined {
    return this.now(() => native.get(this.db, key)) ?? undefined;
  }

  /** For a quick look on this thread. */
  now<T>(look: () => T): T {
    try {
      return look();
    } catch (e) {
      throw fromNative(e);
    }
  }

  /** For work on another thread, which `close` has to wait for. */
  async read<T>(start: () => Promise<T>): Promise<T> {
    if (this.#closing) throw new ScreeError("closed", "the database is closed");
    const work = start();
    this.#reads.add(work);
    try {
      return await work;
    } catch (e) {
      throw fromNative(e);
    } finally {
      this.#reads.delete(work);
    }
  }

  /** Waits for the saves and reads that were started, and lets go of the folder. */
  async close(): Promise<void> {
    if (this.#closing) return;
    this.#closing = true;
    this.#send();
    await Promise.allSettled([...this.#sent.map((g) => g.done.promise), ...this.#reads]);
    clearInterval(this.#alive);
    native.close(this.db);
  }
}

export function freeze<T>(value: T): T {
  if (typeof value === "object" && value !== null) {
    // A list has its own loop, because walking it by key takes several times as long.
    if (Array.isArray(value)) for (const v of value) freeze(v);
    else for (const k in value) freeze((value as Record<string, unknown>)[k]);
    Object.freeze(value);
  }
  return value;
}

/**
 * What searches found, kept once the same one is asked twice with no save in
 * between. `changes` counts the confirmed saves that could make an answer wrong.
 */
export class Answers {
  #cache: Cache;
  /** Hashes of the last searches, each in its own place, so that new ones cost next to nothing. */
  #seen = new Int32Array(1 << 12);

  constructor(bytes: number) {
    this.#cache = new Cache(bytes);
  }

  /** Whether this search was just asked, and nothing was saved since. If not, it's remembered that it was now. */
  again(search: string, changes: number): boolean {
    let h = changes | 0;
    for (let i = 0; i < search.length; i++) h = (Math.imul(h, 31) + search.charCodeAt(i)) | 0;
    const at = (h ^ (h >>> 15)) & (this.#seen.length - 1);
    if (this.#seen[at] === h) return true;
    this.#seen[at] = h;
    return false;
  }

  /** What `keep` was given, if nothing was saved since. */
  get<T>(search: string, changes: number): T | undefined {
    const hit = this.#cache.get(search) as { answer: T; changes: number } | undefined;
    return hit?.changes === changes ? hit.answer : undefined;
  }

  keep(search: string, changes: number, answer: unknown, size: number) {
    this.#cache.set(search, { answer: freeze(answer), changes }, size + 2 * search.length + 200);
  }
}

/**
 * Keeps what was used lately. Two maps instead of a list in order: a document
 * that isn't used while the new map fills up goes when the maps change places.
 */
class Cache {
  #new = new Map<string, { doc: unknown; size: number }>();
  #old = new Map<string, { doc: unknown; size: number }>();
  #seen = new Set<string>();
  #size = 0;
  #half: number;

  constructor(bytes: number) {
    this.#half = bytes / 2;
  }

  get empty() {
    return this.#new.size === 0 && this.#old.size === 0;
  }

  /** Whether this key was asked for before, not long ago. */
  wants(key: string): boolean {
    if (this.#seen.delete(key)) return true;
    if (this.#seen.size >= SEEN) this.#seen.clear();
    this.#seen.add(key);
    return false;
  }

  get(key: string): unknown {
    const hit = this.#new.get(key);
    if (hit !== undefined) return hit.doc;
    const old = this.#old.get(key);
    if (old === undefined) return undefined;
    this.#old.delete(key);
    this.set(key, old.doc, old.size);
    return old.doc;
  }

  set(key: string, doc: unknown, size: number) {
    if (size > this.#half) return;
    this.delete(key);
    if (this.#size + size > this.#half) {
      this.#old = this.#new;
      this.#new = new Map();
      this.#size = 0;
    }
    this.#new.set(key, { doc, size });
    this.#size += size;
  }

  delete(key: string) {
    const hit = this.#new.get(key);
    if (hit !== undefined) {
      this.#new.delete(key);
      this.#size -= hit.size;
    }
    this.#old.delete(key);
  }
}
