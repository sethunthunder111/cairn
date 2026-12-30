# CLAUDE.md: scree

scree is an embedded, log-structured document database with a Rust core and a TypeScript API for Node and Bun. It keeps the easy feel of a JSON-file database and fixes its scaling and durability failures.

## Status

The storage engine is in `crates/engine`. `crates/docs` keeps the indexes and runs searches on it, `crates/node` is what JavaScript calls, and `packages/scree` has the cache and the typed collections. Compaction is `cleanup.rs` in the engine. Hint files, links between collections, expiry and the package for npm don't exist yet. It replaces jsondb-high ([sethunthunder111/jsondb-high](https://github.com/sethunthunder111/jsondb-high)). Read that repo's `LIMITATIONS.md` first, because every design choice here answers a problem it lists. The table in this README maps each problem to its fix.

## Stack (don't change without asking)

- Rust (edition 2024), NAPI-RS, prebuilt binaries for win-x64, linux-x64, linux-arm64, darwin-x64 and darwin-arm64
- TypeScript (strict) API, Bun workspaces, Biome
- Tests: `cargo test` (storage, recovery, compaction) and `bun test` (API)

## Storage design

- **Segments**: append-only files of checksummed records (`len | crc32 | op | key | value`). The active segment rolls over at a size limit.
- **Index**: key to `(segment, offset)`, plus secondary indexes. Persisted as hint files so startup skips scanning the data.
- **Compaction**: runs in the background, rewrites old segments without dead records, then swaps them in atomically.
- **Concurrency**: one writer thread handles writes in order. Readers use immutable snapshots and never wait for compaction.
- **Durability modes**: `strict` (fsync every write), `batch` (group commit, the default) and `relaxed` (fsync on an interval).
- **Cache**: an LRU of decoded documents with a configurable memory limit.

## Hard rules

1. **Never block the JS event loop.** All disk work and anything that grows with data size runs off the main thread, with results returned as promises.
2. **Never drop data silently.** A checksum failure stops startup with a clear error. Recovery (truncate the corrupt tail, or skip it) only happens when the user asks for it.
3. Every write path has a crash test: kill the process at random points, reopen, check that no write the user was told succeeded is lost and nothing is half-written.
4. On-disk formats are versioned from day one.
5. Encryption keys are never logged or written to disk.
6. Publish benchmarks against SQLite (`bun:sqlite`) and jsondb-high, honestly, including where scree loses.

## Workflow

- Work in milestones: storage engine, then recovery, compaction, indexes, query layer and finally the Node bindings. At the end of each, run fmt, clippy and tests, then stop and summarise.
- Ask before adding a dependency to the core crate.

## Out of scope for now

Networking or a server mode, replication, transactions across collections.
