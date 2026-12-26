<p align="center">
  <img src="assets/banner.svg" alt="ferrite" width="720">
</p>

A crash-safe, embedded key-value storage engine in Rust: a log-structured merge tree with a write-ahead log, a manifest and compaction, tested by deterministic simulation.

> **Status: four sprints of six are done.** ferrite has a write-ahead log with crash recovery, an in-memory table that is flushed to sorted files (SSTables) when it's full, a manifest that says which files are live, compaction that merges the sorted files, an engine with `open`, `put`, `get`, `delete` and `close`, and a REPL. A test streams puts, overwrites, deletes and reads into the REPL, kills it with `kill -9` mid-run, and checks that every read saw the writes acknowledged before it, and that after each crash the state is exactly what the caller was told, give or take the one write in flight. Another kills it in the middle of a compaction, and checks that nothing is lost and no deleted key comes back. `ferrite simulate` goes further: power loss, torn writes, failing calls and a process that dies during any of them, all from one seed. Next is the polish. The plan, sprint by sprint, is in [capstone.md](capstone.md).

## Why "ferrite"

Ferrite is iron oxide: rust. Rings of ferrite were also the main memory of computers from the 1950s to the 1970s, and core memory kept its contents when the power went off. A storage engine whose whole job is keeping data through a crash, written in Rust, gets the name.

## What it promises

The fault model:

- Writes may be partial, reordered, or fail outright. `sync` may fail. A crash may discard anything not yet synced.
- **After `sync` returns success, every byte written before it is durable.** That one promise is the whole contract.
- On macOS, `sync` means `F_FULLFSYNC`. A plain `fsync` there stops at the drive's volatile cache.

A write has three outcomes, and the caller can tell them apart:

| A write returns | The data |
|---|---|
| `Ok` | is durable. |
| `KeyTooLarge`, `ValueTooLarge`, `Poisoned` | was never written: these are decided before the first byte goes out. |
| `Io` | was never written: the memtable was full, and the flush or compaction that had to come first failed. Later writes return `Poisoned`. |
| `OutcomeUnknown` | may or may not be there after the next `open`. It's either wholly present or wholly absent, and recovery's answer sticks. |

**A failed `sync` stops all writes.** It's never retried: on Linux the kernel may already have marked the unwritten pages clean, so a retry can "succeed" without writing anything (PostgreSQL's 2018 "fsyncgate"). The write that failed returns `OutcomeUnknown`, the log is cut back to where it ended before that write, and every later write returns `Poisoned` until the engine is reopened, which runs recovery. That keeps at most one write uncertain at any time, and recovery relies on it.

What it does **not** promise:

- Surviving a disk that reports a successful `sync` and then loses the data. No software can; that takes replication or special hardware.
- Surviving ext4 mounted with `data=journal`, where a sync can succeed once the data reaches the journal and the later write to its final place can still fail.
- Surviving a reopen without a reboot in two rare cases after a failed `sync`: cutting the log back failed too (or the process died first), or the `sync` that failed was recovery's own. The uncertain write is then in the page cache and nowhere else. The reopen takes it as written and appends after it, and a power loss leaves a hole there: that write and **every later one in the log** can be lost. Rebooting before the reopen avoids it. Closing the gap would mean writing everything `open` recovers into new files, as LevelDB does.

ferrite doesn't get around the file system's limits. It's robust where it can be, and says plainly where it can't know.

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
- **Small on purpose.** Single-threaded, one process per directory (enforced by a lock file), standard library only: no dependencies, and `unsafe` is forbidden by a crate-level lint.
- **API:** `open`, `put`, `get`, `delete`, `close`.

## What's built

| Module | What it does |
|---|---|
| `storage.rs`, `storage/real.rs` | The `Storage` trait, through which every file operation goes, and `RealStorage` on `std::fs`. |
| `storage/simulated_storage.rs`, `rng.rs` | `SimulatedDisk`: a disk in memory that can lose power. It keeps what calls see and what the platter has, and the changes in between; a power loss keeps, tears or drops each of those on its own. Calls can fail, and the process can die during one. Every choice comes from one seeded generator (SplitMix64). |
| `simulator.rs` | Runs random work on that disk through many crashes, and compares every reopened database with what the caller was told. |
| `header.rs` | The 6-byte header that starts every file: 4 bytes of magic per file kind, then a format version. Creating a file syncs the file and then its directory. |
| `crc.rs` | CRC32C (Castagnoli), table-driven and computed at compile time. |
| `record.rs` | A record: one put or delete with its sequence number. Keys up to 4 KiB, values up to 64 KiB. |
| `log/fragment.rs` | Splits a payload into checksummed fragments in 32 KiB blocks, and parses them back. Pure functions over bytes. |
| `log/mod.rs` | The log that the WAL and the manifest share. `append` returns `Ok` only after a sync, and poisons the log if a write or sync fails. `open` runs recovery: it hands each whole payload to the caller's decoder, which keeps it, calls it damage, or refuses the log; it cuts a torn tail, and refuses mid-log corruption, leaving the file as it is. |
| `wal.rs` | The write-ahead log: records on the shared log, whose decoder also refuses sequence numbers out of order. |
| `memtable.rs` | The newest entry for each key, a value or a tombstone, with its sequence number, and their total size. A cache of the live log, rebuilt by replaying it on every open. |
| `table.rs` | A sorted string table (SSTable): a memtable written once, in key order, as ~4 KiB blocks, an index of each block's last key, and a checksummed footer. `open` reads only the footer and the index, and refuses a cut-off or damaged one; `get` binary-searches the index and reads one block; `iter` yields every entry in key order, one block at a time, and refuses keys out of order. |
| `merge.rs` | The k-way merge under compaction: each key once, with its newest entry, holding one entry of each source at a time. |
| `manifest.rs` | The authority for which files are live. An edit is a list of changes (counters, WALs and tables added or removed) appended to its own log. `FileSet::apply` lands an edit whole or not at all: each change is checked as it's made, and the result is checked for file numbers never handed out, tables past the last sequence, and overlapping sequence ranges. On open, an edit that doesn't apply refuses the manifest. |
| `engine.rs` | The engine. `open` takes the directory's lock, creates the database if there's no manifest (a `rename` commits it), opens exactly the files the manifest names, replays the log into the memtable, removes files a crash left over, and syncs the directory. `put` and `delete` append a record with the next sequence number, and update the memtable only once it's synced. A write that finds the memtable full flushes it first: a new log and a new table, both durable, then one manifest edit that commits them, then the old log is removed. When a flush leaves four tables, a full compaction merges them all into one the same way, and drops every tombstone, which is safe only because it includes every table. `get` reads the memtable, then the tables from the newest sequences to the oldest. |
| `options.rs` | `Options`: the memtable's size limit, 4 MiB by default, and how many tables start a compaction, 4 by default. |
| `main.rs` | The `ferrite <dir>` REPL: `put <key> <value>` and `del <key>` print `ok` once the write is durable; `get <key>` prints the value or `(not found)`; `compact` merges the tables. And `ferrite simulate`, which runs the simulator. |

### The log's format

All integers are little-endian.

```
file      = header (6 bytes), then 32 KiB blocks; the last block is usually shorter
fragment  = checksum u32 | length u16 | kind u8 | payload
kind      = Full 1 | First 2 | Middle 3 | Last 4      (0 is reserved, so zero padding never parses)
record    = sequence u64 | op u8 | key_len u32 | value_len u32 | key | value      (op: Put 1, Delete 2)
```

- The checksum is CRC32C over the length, the kind and the payload, so a damaged fragment header is caught too.
- A record that doesn't fit in what's left of a block is split into `First`, `Middle` and `Last` fragments. No fragment crosses a block boundary.
- If a block has 1 to 6 bytes left, too few for a fragment header, they're zero padding.

**Recovery** reads block by block and joins fragments back into records. After a damaged fragment, it skips to the next block rather than trust a length that may be the damaged part (LevelDB's reader does the same). Damage at the end of the log is the write that was in flight during a crash: recovery cuts it off and syncs. Damage followed by a complete, valid record can't be a torn tail: only one write is ever unsynced, and it's the last one. So `open` refuses with `Corruption` and leaves the file as it is.

### The manifest's format

The manifest is a log in the same format, with header kind `Manifest`. Each payload is one edit:

```
edit    = change*                                   (an empty edit is no bytes)
change  = tag u8 | fields, each a u64
tag     = LastSequence 1 | NextFileNumber 2 | AddWal 3 | RemoveWal 4
        | AddTable 5 (number, min_sequence, max_sequence) | RemoveTable 6
```

Every tag but `AddTable` has one field. An unknown tag, or a change cut short, is damage.

## How it's tested

- **Today:** 286 tests, one file per exercise (`tests/c1_1.rs` to `tests/c4_3.rs`), run on every push on Linux, each checked first against a reference implementation with injected bugs. The write-ahead log's tests fail appends, syncs and truncates on purpose through a wrapping `Storage`, and build damaged logs byte by byte: torn tails, lost blocks, zeros, junk, orphan fragments, records that fail to decode. The manifest's tests replay histories from a reference model, with the changes inside each edit shuffled, and cut the file at every byte. The engine's tests fail each storage call of a creation, a flush and a compaction in turn, then reopen and check that every acknowledged write is there and no file is left over. Run them with `cargo test`; ferrite needs Rust 1.89 or later.
- **Process crashes:** a test streams puts into the REPL, kills it with `kill -9` after a random number of acknowledgments, reopens the directory, and checks that every acknowledged put is there, and that the log is byte for byte what one clean writer would leave. Six crashes in a row on one directory. A process crash keeps whatever reached the kernel's page cache, so this can't tell a synced write from an unsynced one; power loss can. Another test kills the REPL at eight points spread across a compaction, and checks that the manifest names either all the old tables or only the new one.
- **Power loss,** by deterministic simulation: torn, lost and reordered unsynced writes, lost renames, failed calls, and a process that dies during any call, all drawn from one seed. After each crash, the database must hold what the caller was told, give or take the one write in flight, and a later reopen can't change that answer. A failing seed replays exactly:

  ```
  ferrite simulate --count 100000                    # 100,000 random runs
  ferrite simulate --count 20 --bug no-wal-sync      # plant a bug, and see it caught
  ```

  It found a real bug: a process that died between the `rename` that commits a new database and the directory sync after it left a manifest that only the page cache had. The next `open` trusted it, and a power loss then took every write acknowledged since. The engine now passes 100,000 seeds, and 19 deliberate breakages of it, tried on copies, were all caught. Details in [exercises/c4-2.md](exercises/c4-2.md). The technique comes from FoundationDB and TigerBeetle.

Each part is specified before it's written: the specs are in [exercises/](exercises), and each comes with its failing tests.

## Roadmap

| Sprint | What | Ends with | Status |
|---|---|---|---|
| C1 | `Storage`, the write-ahead log, recovery | `kill -9` mid-run; every synced write survives | done |
| C2 | Memtable, reads, tombstones | deletes survive a crash | done |
| C3 | SSTables, manifest, compaction | a crash mid-compaction reopens to a consistent file set | done |
| C4 | Deterministic simulation testing | an injected bug caught by a seed and replayed exactly | done |
| C5 | One axis, measured honestly | a fair benchmark, wins and losses explained | |
| Polish | README, on-disk format, simulator guide | an honest write-up | |
| Wiring | ferrite as an OAuth 2 authorization server's token store | the server's tests pass on ferrite | |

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
