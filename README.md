<p align="center">
  <img src="assets/banner.svg" alt="ferrite" width="720">
</p>

A crash-safe, embedded key-value storage engine in Rust: a log-structured merge tree with a write-ahead log, a manifest and compaction, tested by deterministic simulation.

> **Status: design only.** There is no code yet. The plan, sprint by sprint, is in [capstone.md](capstone.md).

## Why "ferrite"

Ferrite is iron oxide: rust. Rings of ferrite were also the main memory of computers from the 1950s to the 1970s, and core memory kept its contents when the power went off. A storage engine whose whole job is keeping data through a crash, written in Rust, gets the name.

## What it promises

The fault model, stated before any code:

- Writes may be partial, reordered, or fail outright. `sync` may fail. A crash may discard anything not yet synced.
- **After `sync` returns success, every byte written before it is durable.** That one promise is the whole contract.
- **A failed `sync` stops the engine.** The operation returns the error, and every later write is refused until the engine is closed and reopened, which runs recovery. A failed `sync` is never retried: on Linux the kernel may already have dropped the unwritten pages and marked them clean, so a retry can "succeed" without writing anything (PostgreSQL's 2018 "fsyncgate").
- On macOS, `sync` means `F_FULLFSYNC`. A plain `fsync` there stops at the drive's volatile cache.

What it does **not** promise: surviving a disk that reports a successful `sync` and then loses the data. No software can; that takes replication or special hardware.

## Design in brief

```
caller ──▶ Engine ──▶ Storage (trait)
                        ├── RealStorage        std::fs, sync_all
                        └── SimulatedStorage   faults drawn from one seed
```

- **Log-structured.** Writes go to a write-ahead log, then to an in-memory memtable. Full memtables are flushed to immutable sorted files (SSTables), which compaction merges.
- **The disk is the truth.** The log and the manifest are the source of truth; everything in memory is a cache rebuilt from them on open.
- **Sequence numbers.** Every operation carries a monotonic sequence number, never reused after recovery. Reads order data by sequence number, never by file time.
- **All I/O goes through one `Storage` trait**, so a simulated disk can replace the real one without changing the engine.
- **Small on purpose.** Single-threaded, one process per directory (enforced by a lock file), standard library only: no dependencies and no `unsafe`.
- **API:** `open`, `put`, `get`, `delete`, `close`.

## How it's tested

- **Process crashes** from the first sprint: `kill -9` the engine mid-write, reopen, and check that every acknowledged write is there.
- **Power loss** by deterministic simulation: torn writes, lost and reordered unsynced writes, failed syncs, and crashes at any point, all drawn from one random seed. A failing seed replays bit for bit. The technique comes from FoundationDB and TigerBeetle.

## Roadmap

| Sprint | What | Ends with |
|---|---|---|
| C1 | `Storage`, the write-ahead log, recovery | `kill -9` mid-run; every synced write survives |
| C2 | Memtable, reads, tombstones | deletes survive a crash |
| C3 | SSTables, manifest, compaction | a crash mid-compaction reopens to a consistent file set |
| C4 | Deterministic simulation testing | an injected bug caught by a seed and replayed exactly |
| C5 | One axis, measured honestly | a fair benchmark, wins and losses explained |
| Polish | README, on-disk format, simulator guide | an honest write-up |
| Wiring | ferrite as an OAuth 2 authorization server's token store | the server's tests pass on ferrite |

## Not in scope

A network server, SQL, transactions beyond a write batch, secondary indexes, B-trees, compression, bloom filters, background threads, and replication. Each is left out on purpose, to keep the durability argument about storage ordering alone.

## Background

ferrite began as `lzdb`, the capstone of a Zig learning plan. It moved to Rust in December 2026 to become the token store of [an OAuth 2 authorization server written in Rust](https://github.com/zuhaib786/oauth2-in-action-rust). Its architecture follows LevelDB and RocksDB; its testing, FoundationDB and TigerBeetle.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
