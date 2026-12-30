import { expect, test } from "bun:test";
import { Filter } from "./filter";

test("what was added is never new, and most of the rest is", () => {
  const filter = new Filter(new Uint32Array(64), 100); // It has to grow a few times.
  const names = Array.from({ length: 50_000 }, (_, i) => `players/${i * 7}`);
  for (const [i, name] of names.entries()) {
    filter.add(name);
    if (i % 97 === 0) for (let j = 0; j <= i; j += 31) expect(filter.isNew(names[j]!)).toBe(false);
  }
  expect(names.some((n) => filter.isNew(n))).toBe(false);
  const wrong = names.filter((n) => !filter.isNew(`${n}x`)).length;
  expect(wrong).toBeLessThan(names.length / 10);
});

test("it is never sure about other scripts", () => {
  expect(new Filter(new Uint32Array(64), 100).isNew("තේ")).toBe(false);
});
