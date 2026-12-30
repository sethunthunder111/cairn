// The Rust side, and the errors it gives.

import { createRequire } from "node:module";

/** Which open database, as a number, because that is the cheapest thing to hand over. */
export type Db = number;
export type Condition = { field: string; test: string; values: string[] };
export type Problem = { field?: string; sample?: string; ids?: string[] };

type Query = {
  collection: number;
  conditions: Condition[];
  sort?: string;
  down: boolean;
  limit?: number;
  count: boolean;
};
type Found = { problem?: Problem; pages: string[]; count: number; index?: number; read: number };

export const native = createRequire(import.meta.url)("../scree.node") as {
  open(path: string, durability: string, done: (error?: string | null) => void): Promise<Db>;
  close(db: Db): void;
  submit(db: Db, packed: string, changes: string): void;
  get(db: Db, key: string): string | null;
  count(db: Db): number;
  echo(db: Db, key: string, value: string): string;

  addCollection(db: Db, name: string, indexes: { field: string; unique: boolean }[]): number;
  setDefault(db: Db, collection: number, field: string, value?: string): void;
  setUpgraded(db: Db, collection: number, id: string, doc: string): void;
  list(db: Db, collection: number): Promise<object>;
  readList(db: Db, list: object, from: number, count: number): Promise<string>;
  build(db: Db, collection: number): Promise<Problem>;
  takeFilter(db: Db): Promise<{ words: Uint32Array; room: number }>;
  first(db: Db, collection: number, index: number, value: string): string | null;
  matches(doc: string, conditions: Condition[]): boolean;
  find(db: Db, query: Query): Promise<Found>;
  /** Nothing if that isn't certain to be quick. */
  findNow(db: Db, query: Query): Found | null;
};

/**
 * - `invalid`: the document or the call is wrong; `field` names the field if it is one
 * - `unique`: another document has that value in `field`
 * - `conflict`: an `if` didn't hold
 * - `not_found`: an update of a document that isn't there
 * - `full`: the disk is full. Nothing of this save was kept, and later ones may work
 * - `disk`: the disk failed. Nothing more is saved until the database is opened again
 * - `corrupt`: what is on disk is damaged
 * - `locked`: another process has the folder open
 * - `closed`: the database was closed
 */
export type Code = "invalid" | "unique" | "conflict" | "not_found" | "full" | "disk" | "corrupt" | "locked" | "closed";

export class ScreeError extends Error {
  override name = "ScreeError";
  readonly collection?: string;
  readonly field?: string;
  readonly id?: string;

  constructor(
    readonly code: Code,
    message: string,
    about: { collection?: string; field?: string; id?: string } = {},
  ) {
    super(message);
    Object.assign(this, about);
  }
}

/** Errors from Rust are a code, 0x1F and a message. */
export function fromNative(e: unknown): unknown {
  const text = e instanceof Error ? e.message : typeof e === "string" ? e : "";
  const at = text.indexOf("\x1f");
  return at < 0 ? e : new ScreeError(text.slice(0, at) as Code, text.slice(at + 1));
}
