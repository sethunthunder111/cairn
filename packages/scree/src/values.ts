// Checking, copying and changing documents.

import { ScreeError } from "./native";
import type { Schema } from "./types";

export type Fields = { [field: string]: unknown };

/** What the schema makes of it. Throws `invalid` with the first field that is wrong. */
export function check(schema: Schema, doc: unknown, collection: string, what: () => string): Fields {
  const result = schema["~standard"].validate(doc);
  if (result instanceof Promise) {
    throw new ScreeError("invalid", `the schema of ${collection} needs to wait for something, which scree can't do`);
  }
  const issue = result.issues?.[0];
  if (issue === undefined) return (result as { value: Fields }).value;
  const path = issue.path?.map((p) => String(typeof p === "object" ? p.key : p));
  const field = path?.join(".") || undefined;
  throw new ScreeError("invalid", `${what()} doesn't fit its schema: ${field ? `${field}: ` : ""}${issue.message}`, {
    collection,
    field,
  });
}

/**
 * A copy that is the caller's to freeze, without anything JSON would lose or
 * change without a word.
 */
export function copy<T>(value: T, path = ""): T {
  switch (typeof value) {
    case "string":
    case "boolean":
    case "undefined":
      return value;
    case "number":
      if (Number.isFinite(value)) return value;
      break;
    case "object": {
      if (value === null) return value;
      if (value instanceof Date) {
        if (Number.isNaN(value.getTime())) break;
        return new Date(value) as T;
      }
      if (Array.isArray(value)) {
        return value.map((v, i) => {
          if (v === undefined) throw unsaveable(v, `${path}${i}`);
          return copy(v, `${path}${i}.`);
        }) as T;
      }
      const type = Object.getPrototypeOf(value);
      if (type !== null && type !== Object.prototype) break;
      const out: Fields = {};
      for (const k of Object.keys(value)) {
        if (k === "__proto__") throw unsaveable(k, path + k);
        out[k] = copy((value as Fields)[k], `${path}${k}.`);
      }
      return out as T;
    }
  }
  throw unsaveable(value, path.slice(0, -1));
}

function unsaveable(value: unknown, field: string) {
  const what = typeof value === "object" && value !== null ? value.constructor?.name : String(value);
  return new ScreeError("invalid", `${field} can't be saved: ${what}`, { field });
}

/** The document after an update. The one that goes in isn't changed. */
export function patched(doc: Fields, patch: Fields): Fields {
  const out = { ...doc };
  for (const [path, step] of Object.entries(patch)) {
    const names = path.split(".");
    if (names.includes("__proto__")) throw new ScreeError("invalid", "__proto__ isn't a field", { field: path });
    if (names[0] === "id") throw new ScreeError("invalid", "an id can't change", { field: "id" });
    let at = out;
    for (const name of names.slice(0, -1)) {
      const inside = Object.hasOwn(at, name) ? at[name] : undefined;
      if (inside !== undefined && inside !== null && (typeof inside !== "object" || Array.isArray(inside))) {
        throw new ScreeError("invalid", `${path}: ${name} has no fields in it`, { field: path });
      }
      at = at[name] = { ...(inside as Fields) };
    }
    const last = names.at(-1)!;
    const next = after(Object.hasOwn(at, last) ? at[last] : undefined, step, path);
    if (next === undefined) delete at[last];
    else at[last] = next;
  }
  return out;
}

function after(old: unknown, step: unknown, path: string): unknown {
  if (typeof step !== "object" || step === null) return step;
  const [name, ...more] = Object.keys(step);
  if (name === undefined || !name.startsWith("$")) return step;
  const wrong = (why: string) => new ScreeError("invalid", `${path}: ${why}`, { field: path });
  if (more.length > 0) throw wrong("one step for each field");
  const by = (step as Fields)[name];
  switch (name) {
    case "$unset":
      return undefined;
    case "$inc":
      if (typeof by !== "number") throw wrong("$inc takes a number");
      if (old !== undefined && typeof old !== "number") throw wrong("$inc needs a number to add to");
      return (old ?? 0) + by;
    case "$push":
    case "$pull": {
      if (old !== undefined && !Array.isArray(old)) throw wrong(`${name} needs a list`);
      const list = old ?? [];
      if (name === "$push") return [...list, by];
      const same = JSON.stringify(by);
      return list.filter((v) => JSON.stringify(v) !== same);
    }
    default:
      throw wrong(`there is no ${name}`);
  }
}

const DIGITS = "0123456789abcdefghjkmnpqrstvwxyz";
let lastTime = 0;
let random = new Uint8Array(16);

/** 10 characters of time and 16 random ones. Each sorts after the one before it. */
export function newId(): string {
  const now = Date.now();
  if (now > lastTime) {
    lastTime = now;
    crypto.getRandomValues(random);
    for (let i = 0; i < 16; i++) random[i]! &= 31;
    random[0]! &= 15; // Room to count up.
  } else {
    let i = 15;
    while (random[i] === 31) random[i--] = 0;
    random[i]!++;
  }
  let id = "";
  for (let t = lastTime, i = 0; i < 10; i++, t = Math.floor(t / 32)) id = DIGITS[t % 32] + id;
  for (const r of random) id += DIGITS[r];
  return id;
}
