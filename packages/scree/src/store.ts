// Strings in, strings out, plus a cache of parsed documents. The typed
// collections go on top of this.

import { createRequire } from "node:module";

/** Which open database, as a number, because that is the cheapest thing to hand over. */
type Db = number;

export const native = createRequire(import.meta.url)("../scree.node") as {
  open(path: string, durability: string, done: (error?: string | null) => void): Db;
  submit(db: Db, packed: string): void;
  get(db: Db, key: string): string | null;
  count(db: Db): number;
  close(db: Db): void;
  echo(db: Db, key: string, value: string): string;
};

export type Durability = "strict" | "batch" | "relaxed";
/** `undefined` deletes the key. */
export type Change = [key: string, json: string | undefined];

type Waiting = { changes: Change[]; resolve: () => void; reject: (e: Error) => void };

/** Packed text beyond this goes to the engine at once. */
const CHUNK = 32 << 10;
/** How many keys that were read once are remembered. */
const SEEN = 1 << 17;
const CONTROL = /[\x00-\x1f]/;

export class Store {
  readonly db: Db;
  #packed = "";
  #waiting: Waiting[] = [];
  /** Groups handed to the engine. It answers them in order. */
  #sent: Waiting[][] = [];
  /** Keeps the process running while a save isn't confirmed, and only then. */
  #alive = setInterval(() => {}, 2 ** 30).unref();

  #cache: Cache;

  /** `cacheBytes` counts JSON text; the parsed documents take a few times that. */
  constructor(path: string, durability: Durability = "batch", cacheBytes = 64 << 20) {
    this.#cache = new Cache(cacheBytes);
    this.db = native.open(path, durability, (error) => {
      const group = this.#sent.shift()!;
      if (this.#sent.length === 0) this.#alive.unref();
      // Again, because someone may have read the old document while this was on its way.
      this.#forget(group);
      if (error == null) for (const w of group) w.resolve();
      else for (const w of group) w.reject(new Error(error));
    });
  }

  /** Resolves once the save is as safe as the durability mode promises. */
  save(changes: Change[]): Promise<void> {
    let packed = "";
    for (const [key, json] of changes) {
      if (CONTROL.test(key)) return Promise.reject(new TypeError("a key can't have control characters"));
      packed += json === undefined ? `-${key}\x1e` : `+${key}\x1f${json}\x1e`;
    }
    this.#packed += packed + "\x1d";
    return new Promise((resolve, reject) => {
      // Everything saved in the same turn goes over in one call, or a few when it
      // is a lot, so that the engine can start on the first while we pack the rest.
      if (this.#waiting.push({ changes, resolve, reject }) === 1) queueMicrotask(this.#send);
      if (this.#packed.length > CHUNK) this.#send();
    });
  }

  #send = () => {
    if (this.#waiting.length === 0) return;
    const packed = this.#packed;
    const waiting = this.#waiting;
    this.#packed = "";
    this.#waiting = [];
    this.#forget(waiting);
    try {
      native.submit(this.db, packed);
    } catch (e) {
      for (const w of waiting) w.reject(e as Error);
      return;
    }
    if (this.#sent.push(waiting) === 1) this.#alive.ref();
  };

  #forget(group: Waiting[]) {
    if (this.#cache.empty) return;
    for (const w of group) for (const [key] of w.changes) this.#cache.delete(key);
  }

  /**
   * The parsed document. Treat it as read-only: from the second read on, everyone
   * who asks gets the same frozen one.
   */
  getDoc(key: string): unknown {
    const hit = this.#cache.get(key);
    if (hit !== undefined) return hit;
    const json = native.get(this.db, key);
    if (json === null) return undefined;
    const doc = JSON.parse(json);
    // Freezing costs more than reading, so a document has to be asked for twice.
    if (this.#cache.wants(key)) this.#cache.set(key, freeze(doc), json.length);
    return doc;
  }

  get(key: string): string | undefined {
    return native.get(this.db, key) ?? undefined;
  }

  close() {
    native.close(this.db);
  }
}

function freeze(value: unknown): unknown {
  if (typeof value === "object" && value !== null) {
    // A list has its own loop, because walking it by key takes several times as long.
    if (Array.isArray(value)) for (const v of value) freeze(v);
    else for (const k in value) freeze((value as Record<string, unknown>)[k]);
    Object.freeze(value);
  }
  return value;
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
