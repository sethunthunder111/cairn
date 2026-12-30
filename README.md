# scree

scree is an embedded document database for Node and Bun with a Rust core. You get the simple "just a file next to my app" feel of a JSON database without its usual failures: no freeze while saving, no reading the whole file on startup, no silently lost writes.

## Status

The storage engine works (`crates/engine`), and so do typed collections on top of it (`packages/scree`): saving, reading, searching, indexes and watching for changes. Files that are mostly replaced or deleted documents are rewritten in the background. It isn't on npm yet. It reads the whole log when it opens. This is a fresh start based on **jsondb-high** ([sethunthunder111/jsondb-high](https://github.com/sethunthunder111/jsondb-high)). It was fast (about 90k ops/sec in memory) and had a good API, and its own `LIMITATIONS.md` named the problems scree is designed to fix.

## Problems scree fixes

| jsondb-high problem | scree's answer |
|---|---|
| Every save serialises the whole dataset, blocking the event loop for seconds | Append-only log segments. A write only appends its own record. |
| Startup parses one giant JSON file | Segment files plus a compact index. Startup reads the index, not all the data. |
| The whole database must fit in RAM | Hot data cached in memory, cold data read from disk on demand |
| One global `RwLock`, and saves block all reads and writes | Writes serialised through one writer thread, reads lock-free from immutable snapshots, compaction in the background |
| The WAL never called `fsync` | Configurable durability: `fsync` per write, per batch or on an interval |
| Corrupted WAL lines were silently skipped | Checksummed records. Corruption is reported and recovery is explicit. |
| Indexes duplicated in a JS `Map` | Indexes live in Rust only |
| No schema, so bad writes rot the data | Optional Zod (or Standard Schema) validation per collection |

## Features to keep from jsondb-high

- Dot-path keys: `db.set("user.1.name", "Alice")`
- Secondary indexes on fields
- MongoDB-style queries and aggregations (sum, avg, min, max, groupBy, distinct)
- TTL keys
- Change subscriptions (pub/sub)
- Before and after hooks
- Optional AES-256-GCM encryption at rest
- Export to plain JSON at any time

## Usage

```ts
import { scree, collection } from "scree";
import { z } from "zod";

const Player = z.object({
  id: z.string(),
  email: z.email(),
  name: z.string(),
  coins: z.number().int().default(0),
});

const db = await scree("./data", {
  players: collection(Player, { unique: ["email"], index: ["coins"] }),
});
const { players } = db;

const will = await players.insert({ email: "will@example.com", name: "Will", coins: 100 });
await players.get(will.id); // or players.get({ email: "will@example.com" })
await players.update(will.id, { name: "W", coins: { $inc: 5 } });
await players.find({ coins: { $gte: 50 } }).sort("-coins").limit(10);

// Both or neither.
await db.write((tx) => {
  tx.players.update(will.id, { coins: { $inc: -20 } }, { if: { coins: { $gte: 20 } } });
  tx.players.update(friend.id, { coins: { $inc: 20 } });
});
```

Any [Standard Schema](https://standardschema.dev) works in place of Zod, as long as it doesn't have to wait for something. A new field needs a fixed default, which old documents get when they are read. For a renamed field, give `collection` an `upgrade` function. Dates are saved as text, so use `z.coerce.date()`.

## Stack

- Rust core through NAPI-RS, with prebuilt binaries so users don't need Rust installed
- TypeScript API, Bun for development

## Development

```sh
cargo test --release
bun install && bun run build && bun test packages
bun run bench                                       # against bun:sqlite and lmdb-js
SCREE_KILLS=1000 cargo test --release --test kill   # a longer crash test
SCREE_RUNS=5000 cargo test --release -p scree-engine --features simulate --test power   # power cuts, Linux and macOS
```

The crash test kills a process while it saves, opens what is left, and checks that every confirmed save is there and whole. Another set of tests makes the damage a power cut can leave: the log cut at every byte, every byte flipped, and disk sectors that never arrived. And `power.rs` runs the engine on a made-up disk that fails now and then, and cuts its power at random moments: of everything that wasn't flushed by then, each piece is there or isn't, in any mix. No test has cut the power of a real machine yet.
