# scree

scree is an embedded document database for Node and Bun with a Rust core. You get the simple "just a file next to my app" feel of a JSON database without its usual failures: no freeze while saving, no reading the whole file on startup, no silently lost writes.

## Status

The storage engine works (`crates/engine`): saving, reading and recovery, with a thin JavaScript layer on it (`packages/scree`). There is no compaction, secondary index, query or typed API yet, so it isn't ready to use. For now it reads the whole log when it opens. This is a fresh start based on **jsondb-high** ([sethunthunder111/jsondb-high](https://github.com/sethunthunder111/jsondb-high)). It was fast (about 90k ops/sec in memory) and had a good API, and its own `LIMITATIONS.md` named the problems scree is designed to fix.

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

## Usage (planned)

```ts
import { scree, collection } from "scree";

const db = await scree("./data", {
  users: collection(User, { unique: ["email"], index: ["age"] }), // User is a Zod schema
});

await db.users.insert({ name: "Alice", email: "alice@example.com", age: 30 });
await db.users.find({ age: { $gte: 18 } }).sort("name").limit(20);
```

## Stack

- Rust core through NAPI-RS, with prebuilt binaries so users don't need Rust installed
- TypeScript API, Bun for development

## Development

```sh
cargo test --release
bun install && bun run build && bun test packages
bun run bench                                       # against bun:sqlite and lmdb-js
SCREE_KILLS=1000 cargo test --release --test kill   # a longer crash test
```

The crash test kills a process while it saves, opens what is left, and checks that every confirmed save is there and whole. Another set of tests makes the damage a power cut can leave: the log cut at every byte, every byte flipped, and disk sectors that never arrived. No test has cut the power of a real machine yet.
