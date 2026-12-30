// Remembers which keys and unique values may exist, in a few bits each.
//
// Most inserts are of something new, and this can say so without asking Rust,
// which in the middle of many saves is busy with the ones before. It is never
// wrong about something new. If it isn't sure, Rust has the answer.

/** Bits for each name when a part is full. About 1 in 50 new names looks familiar then. */
const BITS = 16;

/** Has to be the same as `hash` in `filter.rs`. 0 for text that isn't plain ASCII. */
function hash(name: string): number {
  let h = 0x811c9dc5;
  for (let i = 0; i < name.length; i++) {
    const c = name.charCodeAt(i);
    if (c > 127) return 0;
    h = Math.imul(h ^ c, 0x01000193);
  }
  return h || 1;
}

/** Which bits of a word stand for this name. */
function bits(h: number): number {
  const m = Math.imul(h ^ (h >>> 15), 0x85ebca6b);
  return (1 << (m >>> 27)) | (1 << (m >>> 22)) | (1 << (m >>> 17)) | (1 << (m >>> 12));
}

export class Filter {
  /** Each has twice the room of the one before. */
  #parts: Uint32Array[];
  #room: number;

  /** The words that Rust filled when the database was opened, with room for `room` more names. */
  constructor(words: Uint32Array, room: number) {
    this.#parts = [words];
    this.#room = room;
  }

  add(name: string) {
    const h = hash(name);
    if (h === 0) return;
    let words = this.#parts.at(-1)!;
    if (this.#room-- <= 0) {
      words = new Uint32Array(words.length * 2);
      this.#parts.push(words);
      this.#room = (words.length * 32) / BITS;
    }
    words[h & (words.length - 1)]! |= bits(h);
  }

  /** Whether this name was certainly never added. */
  isNew(name: string): boolean {
    const h = hash(name);
    if (h === 0) return false;
    const b = bits(h);
    for (const words of this.#parts) {
      if ((words[h & (words.length - 1)]! & b) === (b | 0)) return false;
    }
    return true;
  }
}
