# ferrite: spec and roadmap

This file is the whole plan: the contract, the design rules, and the sprints. It merges the two Zig-era files from `lzig` (`objective.md`, the spec, and `capstone.md`, the roadmap) into one source of truth. If the code and this file disagree, fix one of them in the same commit.

**Status (2026-12-26):** C1 is done: C1-1 (steps 1–2), C1-2 (steps 3–5), C1-3 (steps 6–7) and C1-4 (steps 8–9). C2 is done: C2-1 (steps 1–5) and C2-2 (the demo). C3-1 is done: the SSTable format (step 1, [exercises/c3-1.md](exercises/c3-1.md)). C3-2 is done: the manifest and the shared `log/` module (step 4, [exercises/c3-2.md](exercises/c3-2.md)). C3-3 is done: flush, WAL generations and the read path (steps 2, 3, 5, 7 and 8, [exercises/c3-3.md](exercises/c3-3.md)). C3-4 is done: compaction and the demo (step 6, [exercises/c3-4.md](exercises/c3-4.md)), so C3 is done. C4 is done, in three exercises: C4-1, a simulated disk that can lose power (step 1 and part of 2, [exercises/c4-1.md](exercises/c4-1.md)); C4-2, failing calls, the reference model, the loop over seeds, and the bug it found (steps 2 to 5, [exercises/c4-2.md](exercises/c4-2.md)); C4-3, `ferrite simulate` (the demo, [exercises/c4-3.md](exercises/c4-3.md)). Next: the polish.

## Resuming a session

Say **"I'm at C3, step 4"** (or "the C3 demo"), and both of us know where that is, what is already true, and what comes next. Each sprint below has the same parts:

- **Goal:** the one sentence that matters.
- **Read before:** read these before writing code. Skim; don't memorize.
- **Steps:** the ordered work.
- **Rust notes:** where Rust and std change the plan.
- **Traps:** the mistakes the sprint is designed to make you feel.
- **Done when:** the bar to move on.
- **Demo:** the crash, recover, verify run that closes the sprint.

## Open decisions

Each has a recommendation. Decide by the point named.

| Decision | Options | Recommendation | Decide by |
|---|---|---|---|
| `Storage` dispatch | generic `Engine<S: Storage>`, or `Box<dyn Storage>` | Generic. The simulator is just another type, and the trait can have an associated `File` type. | C1 step 1 |
| When `F_FULLFSYNC` fails | stop, or fall back to plain `fsync` | Stop. std has no fallback, and one would need `libc` and `unsafe`. On a filesystem without `F_FULLFSYNC`, every sync fails and the engine refuses writes, which is honest. | C1 step 1 |
| Crate layout | one crate, or a workspace | **Decided 15 Dec:** one crate, with the library in `src/lib.rs`, a `ferrite` binary for the REPL and `ferrite simulate`, and the tests in `tests/`. The crate root exports only the API: `Engine`, `Storage`, `RealStorage`, `Error`, `HeaderError`, `MAX_KEY_LEN`, `MAX_VALUE_LEN`. The internals are `#[doc(hidden)] pub mod`s, public only so the tests can reach them by path (`ferrite::wal::Wal`). Each module imports an item from its home module (`use crate::record::Record;`), never from root re-exports. Directories wait for C3, where a `log/` module would hold the framing and recovery that the WAL and the manifest share. | done; directories at C3 |
| Error type | hand-written enum, or `Box<dyn Error>` | Hand-written: `Io`, `Header` (C1-1), `Corruption`, `KeyTooLarge` and `ValueTooLarge` (C1-2), `OutcomeUnknown` (the write that failed) and `Poisoned` (every write after it) (C1-3). | C1 |
| Sprint format | spec and failing tests first, or lesson, build, review | Spec and failing tests first, as in the OAuth exercises: Claude drafts them, you review, then you implement. | before C1 |
| C5 axis | throughput, crash hardening, or range queries | Range queries: the wiring needs prefix scans anyway. | end of C4 |
| License | MIT, Apache-2.0, both, other | **Decided 12 Dec:** both, at the user's option (`MIT OR Apache-2.0`), the usual pair for Rust crates. | done |

---

## The contract

Read once; re-read at every sprint. Everything below serves it.

**The fault model:**

- Writes may be partial, reordered, or fail outright.
- `sync` may fail.
- A crash may discard any data not yet synced.
- **After `sync` returns success, the bytes written before it are durable.** That single promise is the point of the whole engine.
- ferrite does **not** survive a disk that lies about `sync`. That needs replication or special hardware, both out of scope.
- Nor a file system that reports a sync as successful and loses the data later: ext4 with `data=journal`, where a sync succeeds once the data is in the journal, and the later write to its final place can still fail (Rebello et al.).

**A failed `sync` stops the engine.** After a failed sync, the state of everything written since the last good one is unknown. On Linux, the kernel may already have marked those dirty pages clean, so a retried `fsync` can succeed without writing them (PostgreSQL's 2018 "fsyncgate"). So ferrite never retries. The operation returns `OutcomeUnknown`, the writer truncates the WAL back to where it ended before that operation, and every later write returns `Poisoned` until `close` and `open`. Reads may continue. This also keeps at most one operation ambiguous at any moment, which the torn-tail rule (C1) and the reference model (C4) both rely on.

**Recovery reads through the page cache, not from the disk** (Rebello et al., finding #8). After a failed `fsync`, ext4 and XFS keep the new bytes in the cache, in a page marked clean, so a reopen in the same boot could read a record that was never written and lose it later. The truncate removes those bytes from the cache, and `open` syncs before it returns, so whatever recovery finds is durable. If the truncate fails too, or the process dies before it, or the sync that failed was `open`'s own, that record can still be found and later lost, **and every record appended after it goes with it** (corrected in C4-2: this used to say only the one record). Closing the gap means writing what `open` recovered into new files. Details in [exercises/c1-3.md](exercises/c1-3.md).

**Three outcomes for a write.** `Ok` means durable. An error decided before the first byte goes out (`KeyTooLarge`, `ValueTooLarge`, `Poisoned`) means never written. `OutcomeUnknown` means either: after the next `open` the operation is wholly present or wholly absent, and recovery's answer sticks, except in the double failure above. FoundationDB's `commit_unknown_result` is the precedent. ferrite doesn't get around the file system's limits: it's robust where it can be, and says plainly where it can't know.

**On macOS, `sync` means `F_FULLFSYNC`.** Plain `fsync` on macOS only hands data to the drive, which may hold it in a volatile cache through a power loss. std's `File::sync_all` already calls `fcntl(fd, F_FULLFSYNC)` on Apple platforms, with no fallback (checked in std's source, 2026-12-06).

**Two crash classes; never conflate them:**

- **Process crash** (`kill -9`): unsynced data may vanish; recovery must stay consistent. Tested from C1.
- **Power loss** (torn writes, lost or reordered unsynced writes): only the simulator (C4) tests these.

## Invariants

These hold in every sprint.

- **The disk is the truth.** The log and the manifest are the source of truth. Every in-memory structure is a cache rebuilt from them.
- **Sequence numbers.** Every operation, WAL record and SSTable entry carries a monotonic `u64` sequence number. The manifest persists `last_sequence`, and numbers are never reused after recovery. "Newest file wins" is not a correct ordering model after recovery and compaction.
- **Nothing fallible after `sync`.** Every check that can return an error (size limits, encoding, reserving memory) happens before the record is synced. A record must never be durable while `put` returns an error. (In Rust, running out of memory aborts the process. That is a crash, which the fault model already allows; it can't report failure for a durable write.)
- **The API is `open / put / get / delete / close`.** The REPL is just a client.
- **Single-threaded by design.** The API isn't thread-safe; flush and compaction run inline; callers serialize access. This keeps the durability argument about storage ordering rather than data races. Background compaction is out of scope. Adding it later would need pinned immutable versions (or a read lock held through each lookup), so that obsolete files can't be deleted while a reader still uses them; a lock around only the live-set swap isn't enough.
- **One process per directory, enforced.** `open` takes an exclusive lock on a `LOCK` file and fails if it's held. The lock is released on `close`, and by the OS if the process dies.
- **std only.** No third-party crates and no `unsafe`.
- **Test by simulating faults, not by hoping.**

## The `Storage` trait

All engine I/O goes through one trait from the first commit, so the simulator drops in at C4 without a rewrite. The engine never touches `std::fs` directly. Settled in C1-1 (9 Dec); the reasons for each choice are in [exercises/c1-1.md](exercises/c1-1.md):

```rust
pub trait Storage {
    type File;

    fn create(&mut self, name: &str) -> io::Result<Self::File>;
    fn open(&mut self, name: &str) -> io::Result<Self::File>;
    fn read_at(&self, file: &Self::File, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn append(&mut self, file: &mut Self::File, data: &[u8]) -> io::Result<()>;
    fn size(&self, file: &Self::File) -> io::Result<u64>;
    fn truncate(&mut self, file: &mut Self::File, len: u64) -> io::Result<()>;
    fn sync(&mut self, file: &Self::File) -> io::Result<()>;
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&mut self, name: &str) -> io::Result<()>;
    fn list(&self) -> io::Result<Vec<String>>;
    fn sync_dir(&mut self) -> io::Result<()>;
    fn lock(&mut self) -> io::Result<()>; // held until the Storage is dropped
}
```

C1 ships `RealStorage` over `std::fs`. C4 adds `SimulatedStorage`.

## Rust notes

**`RealStorage` over std** (macOS and Linux only, so `std::os::unix` is allowed):

| Operation | std | Note |
|---|---|---|
| `create` | `OpenOptions` with `create_new(true)` | Never `File::create`: it truncates an existing file. |
| `read_at` | `std::os::unix::fs::FileExt::read_exact_at` | Positional, no shared cursor. |
| `append` | `write_all` on a file opened with `append(true)` | Never bare `write`: it may write fewer bytes. |
| `size` | `file.metadata()?.len()` | |
| `truncate` | `File::set_len` | Not durable until the next `sync`. |
| `sync` | `File::sync_all` | `F_FULLFSYNC` on macOS, `fsync` on Linux. |
| `sync_dir` | `File::open(dir)?.sync_all()` | Tested on macOS APFS, 2026-12-06: works. |
| `rename` | `std::fs::rename` | Atomic replace on POSIX; not durable until `sync_dir`. |
| `remove` | `std::fs::remove_file` | Not durable until `sync_dir`. |
| `list` | `std::fs::read_dir`, then sort | `read_dir`'s order is unspecified. |
| `lock` | `File::try_lock` (std since 1.89) | `flock` underneath. Tested on macOS, 2026-12-06: a second handle, even in the same process, gets `WouldBlock`. |

**Written by hand, to keep the std-only rule:**

- **CRC32C:** the Castagnoli polynomial, table-driven, with the table built by a `const fn`. Check value: CRC32C of `"123456789"` is `0xE306_9283`.
- **The simulator's PRNG:** SplitMix64, or xoshiro256** seeded through SplitMix64.
- **Integer encoding:** fixed-width, little-endian (`to_le_bytes` / `from_le_bytes`).

**std pieces the Zig plan built by hand:**

- The memtable is a `BTreeMap`.
- SSTable index search is `slice::partition_point`.
- The k-way merge is a `BinaryHeap` with `Reverse`.

**Traps that are specific to Rust:**

- **`BufWriter` swallows errors on drop.** Dropping one flushes it and ignores the error. In the WAL, build each block in a `Vec<u8>` and `write_all` it; if you use a `BufWriter`, call `flush()` before `sync`.
- **`?` after a successful sync** reports failure for a durable write. The `put` path has no error exit after the sync.
- **`as` casts truncate silently, and slicing panics.** When parsing disk data, use `u32::try_from`, `checked_add` and `slice.get(..)`. A corrupt file must produce `Corruption`, never a panic and never a huge allocation.
- **A short read at the end of the WAL is the torn tail**, not an I/O error. Map `UnexpectedEof` from `read_exact_at` to "end of valid data" in recovery.
- **`HashMap` iteration order changes between runs**, because `RandomState` seeds itself randomly per process. Anything that iterates a `HashMap` breaks seed replay in C4. Use `BTreeMap`, or never iterate.
- **No clock in the engine.** `SystemTime` and `Instant` make runs unrepeatable. Only the benchmark binary reads a clock.
- **Don't do I/O that matters in `Drop`.** Drop can't return errors. `close` is an explicit method; dropping without it is just a crash, which recovery handles.

---

## Map

| Sprint | Theme | Budget | Closes with |
|---|---|---|---|
| C1 | `Storage`, WAL, recovery | 5 sessions | `kill -9` mid-run; every synced write survives |
| C2 | Memtable, reads, tombstones | 4 sessions | deletes survive a crash |
| C3 | SSTables, manifest, compaction | 7 sessions | a crash mid-compaction reopens to a consistent file set |
| C4 | Deterministic simulation testing | 7 sessions | a real bug found and replayed by seed |
| C5 | One axis, measured honestly | 5 sessions | a fair benchmark, wins and losses explained |
| Polish | Write-up | 1 session | the README tells the truth |
| Wiring | ferrite under the OAuth 2 authorization server | about 2 weeks | the server's tests pass on ferrite |

A session is one sitting. The budgets come from the Zig plan's day counts. Dates live in the vault todo, not here.

---

## C1: `Storage`, write-ahead log, recovery

**Goal:** the durability core. After a `kill -9`, every acknowledged write is present, a torn trailing record is truncated, and the WAL is clean for new appends, all behind the `Storage` trait.

**Read before:**

- Pillai et al., "All File Systems Are Not Created Equal: On the Complexity of Crafting Crash-Consistent Applications" (OSDI 2014). Real applications lose data by assuming ordering and atomicity that filesystems don't promise.
- CS:APP, ch. 10 (System-Level I/O): file descriptors, short counts, what `read` and `write` promise.
- LevelDB, [`doc/log_format.md`](https://github.com/google/leveldb/blob/main/doc/log_format.md): the format this sprint implements.
- During C1: Rebello et al., "Can Applications Recover from fsync Failures?" (USENIX ATC 2020). Why a failed sync stops ferrite.
- Reference only: the Zig attempt in `~/Downloads/Projects/lzig/src/lzdb/` (`storage.zig`, `header.zig`) reached step 2.

**Steps:**

1. **The `Storage` trait and `RealStorage`.** Get a round trip passing first: create, write, sync, read. Add `lock` on a `LOCK` file; `open` fails if another handle holds it.
2. **File headers.** Every on-disk file starts with `magic + format_version`. An unknown version is rejected, never guessed. After creating a file and syncing its header, sync the directory: a new file's directory entry isn't durable until then, and a power loss could erase the whole WAL, acknowledged writes included.
3. **WAL framing: LevelDB-style fixed 32 KiB blocks.** Settled in C1-2: blocks are counted from the start of the file, so the 6-byte file header is the start of block 0.
   - A logical operation is encoded as `sequence | kind | key_len | value_len | key | value`.
   - It is split into `full / first / middle / last` fragments as needed. **No fragment crosses a block boundary.**
   - If a block has fewer bytes left than a fragment header, they are zero-filled (LevelDB's trailer rule).
   - Fragment kind 0 is reserved, so zero padding never parses as a fragment.
4. **The fragment frame:** `checksum | length | fragment_kind | payload`. The checksum is CRC32C over **length, kind and payload** (everything but itself), so corruption of the frame header is detected. CRC32C, not a cryptographic hash: it has to catch torn writes and bit flips, not an attacker.
5. **Hard limits.** Define maximum key, value and record sizes. Settled in C1-2: keys up to 4 KiB, values up to 64 KiB. Recovery validates lengths and arithmetic **before allocating or slicing**.
6. **The WAL writer.** Append-only. `put` returns `Ok` only after the record is synced, and nothing that can fail runs after the sync. A failed append or sync returns `OutcomeUnknown`, truncates the WAL back to where it ended before the operation, and poisons the writer until reopen. Settled in C1-3.
7. **Recovery with tail repair** (the hard part; not "stop at corruption"):
   - Validate every fragment, reassemble complete logical operations, and track `last_valid_offset`: the end of the last fully valid operation.
   - A short or torn fragment, or an incomplete fragment chain, in the **final block** is expected after a crash. **Truncate** the WAL back to `last_valid_offset`, then **sync before the first new append**. Otherwise a later power loss can bring back the old torn bytes next to half-written new ones, and a stale `first` fragment can chain with a new `last` into an operation nobody wrote. Settled in C1-3: `open` syncs before it returns, whether or not it cut anything, which also makes a poisoned writer's unsynced truncate durable.
   - Block boundaries let recovery resynchronize and inspect later blocks. After a fragment error, recovery skips to the next block rather than trusting a length that may be the damaged part (LevelDB's reader does the same), so damage hides the rest of its block. Damage is **mid-log corruption, which is fatal** (refuse to open rather than silently drop later records) **only if a complete, valid operation appears after it**. Damage followed only by zeros, junk, or orphan `middle`/`last` fragments is a torn tail: truncate.
   - Why not "any non-empty later block is fatal": unsynced writes can be reordered, so an operation spanning blocks K and K+1 can lose its block-K part and keep its block-K+1 part after a power loss. That is a legal crash state and must reopen. The relaxed rule is safe because `put` syncs before returning and a failed sync stops all writes, so only the one in-flight operation can be unsynced, and if part of it is missing, it can't also be complete. Bit rot inside the *last* acknowledged operation looks the same as a torn tail and is truncated; silent corruption of synced data is outside the fault model.
8. **The engine skeleton:** `open / put / get / delete / close` (`get` and `delete` may be stubs until C2). The REPL lives in the `ferrite` binary. Settled in C1-4: `Engine<S: Storage>` owns its storage, and `get` and `delete` wait for C2 rather than exist as stubs. `open` takes the lock before touching any file, creates a missing `WAL`, replaces a torn header (fewer than 6 bytes, which can hide no record), and returns every other error with the file untouched. The next sequence number is the last recovered record's plus one.
9. **The crash harness.** A test spawns the `ferrite` binary as a child process (`std::process::Command`). The child puts keys and prints each key once `put` returns. The test kills it with `Child::kill` (SIGKILL on Unix) at a random moment, reopens the directory, and checks that every printed key is present. Settled in C1-4: six rounds on one directory, each killed after 1 to 20 acknowledgments. The log must hold every acknowledged put, at most one more, and be byte for byte what one writer would leave. A process crash keeps whatever is in the page cache, so this harness can't catch an acknowledgment sent before the sync: catching that is C4's job.

**Rust notes:** never open the WAL with `File::create` (it truncates). Treat a short read at the end as the torn tail. Test CRC32C against its check value before using it.

**Traps:**

- Acknowledging `put` before the sync returns.
- An error path after the sync: a durable record reported as failed.
- Treating mid-log corruption like a torn tail (a valid operation after the damage means fatal, not truncate). And the reverse: refusing to open when the damage is only the reordered, torn in-flight operation.
- Retrying a failed sync, or appending after one.
- Truncating a torn tail without syncing, or creating the WAL without syncing its directory.
- Letting a fragment cross a block boundary, which defeats resynchronization.

**Done when:** you can state exactly which writes survive a process crash and why `sync` is the boundary; recovery truncates a torn tail and treats mid-log corruption as fatal; a failed sync stops all writes until reopen.

**Demo:** put keys, `kill -9` mid-run, reopen: every acknowledged write is present, the torn trailing record is truncated, and the WAL takes new appends.

---

## C2: Memtable, reads, tombstones

**Goal:** reads work, deletes are durable tombstones, and the memtable is provably a pure function of the log.

**Read before:** LevelDB, [`doc/impl.md`](https://github.com/google/leveldb/blob/main/doc/impl.md): short, what each file is for, and how recovery uses the log.

**Steps:**

1. **The memtable is a `BTreeMap<Vec<u8>, Entry>`**, where an entry is a value or a tombstone, with its sequence number. It's rebuilt entirely from the WAL on recovery. Settled in C2-1: `Memtable::get` has three answers (a value, a tombstone, or never seen), because C3 must tell "deleted" from "look in the SSTables"; `Engine::get` returns an owned value in a `Result`, so the signature survives C3's file reads, and a key too long to exist is `Ok(None)`.
2. **The `put` order:** encode and check, append, sync, then update the memtable.
3. **`delete` writes a durable tombstone**: a real WAL record with its own sequence number. A forgotten delete is a resurrected key. Settled in C2-1: `delete` writes a tombstone every time, even for a key the memtable doesn't have. Skipping it is sound in C2 but unsound in C3, where the key may be in an SSTable. `put` and `delete` share one write path.
4. **`get`:** look up the memtable; a tombstone means "not found".
5. **Recovery:** replay the WAL into a fresh memtable. The invariant to defend: throw the memtable away, replay, and get the same state. Settled in C2-1: sequence numbers must strictly increase through the log, starting above 0, because replay lets the last record win. `Wal::open` checks it before cutting a torn tail, and returns `Corruption` with the file untouched.

**Rust notes:**

- The Zig plan used a hash map and sorted it at flush time. A `BTreeMap` is already sorted, so C3's flush needs no sort.
- Its iteration order is deterministic, which C4 needs.
- Two memtables can be compared with `==`, so "replay gives the same state" is an assertion, not a judgment call.
- The Zig plan's key-lifetime trap (the caller's buffer freed under the map) can't happen in safe Rust: the map owns its keys.

**Traps:**

- Updating the memtable before the WAL sync.
- A tombstone that isn't durable, or has no sequence number: the key comes back after recovery.
- A check after the sync that can fail (a size limit, say): a durable write reported as failed.

**Done when:** for any key you can name the authority (the log) and the cache (the memtable); a `delete` survives a crash; no error path exists after a successful sync.

**Demo:** interleave puts, overwrites and deletes; crash; recover. Reads return the last acknowledged value, or "not found" for deleted keys. Settled in C2-2: the REPL's `get` prints the value or `(not found)`, and `del` prints `ok`. The harness checks every read during the run against the writes acknowledged before it, and after each crash the whole state against two allowed answers: what the caller was told, or that plus the in-flight write. That's C4's three-state model, under `kill -9` only.

---

## C3: SSTables, manifest, compaction (the LSM core)

**Goal:** flush memtables to immutable sorted SSTables, make the **manifest** the authority for the live file set, and survive a crash at any step of flush, rotation or compaction.

The largest sprint. The reference is LevelDB and RocksDB, not TigerBeetle.

**Read before:**

- RocksDB, [MANIFEST](https://github.com/facebook/rocksdb/wiki/MANIFEST): why a `rename` is not a transaction, and why you need a manifest. Read it carefully; it is the key to the sprint.
- RocksDB, [Compaction](https://github.com/facebook/rocksdb/wiki/Compaction): styles, tombstone-drop rules, amplification trade-offs.
- LevelDB, [`doc/table_format.md`](https://github.com/google/leveldb/blob/main/doc/table_format.md).
- CS:APP, ch. 6 (The Memory Hierarchy): storage devices and locality, which is why SSTables are read in blocks.

**Steps:**

1. **The SSTable writer.** Flush a frozen memtable to an immutable sorted file: data blocks, an index and a footer. Checksums protect the structure and the footer enough to reject an incomplete file. (Checksums on every data block are C5's crash-hardening axis, not this sprint's.)
2. **The read path:** the memtable, then SSTables ordered by **sequence number**, never by file time. Within an SSTable, binary-search the index.
3. **The read invariant (prove it):** each flush produces an SSTable whose sequence range is strictly newer than every existing one. Full compaction replaces the selected ranges with their combined range, and later flushes stay strictly newer. So live SSTable ranges stay **disjoint and totally ordered**, and the first match from newest to oldest is authoritative.
4. **The MANIFEST.** An append-only, synced log of file-set edits, using the **same block framing and corruption policy as the WAL** (reuse C1's code). On open, the manifest *defines* the live set. It carries `last_sequence`, `next_file_number`, the active WAL generations and the live SSTables. Numbers are never reused.
5. **WAL rotation by generations.** Never truncate the only WAL in place during a flush:
   1. Freeze the current memtable; start a **new** WAL and a new mutable memtable.
   2. Flush the frozen memtable to a new SSTable; sync it.
   3. Install it through the manifest (sync the manifest, then the directory).
   4. **Only then** delete the old WAL generation.

   Settled in C3-3: the flush runs inline, in the write that finds the memtable full, before that write's append. So the new WAL, the table and the old WAL's removal go in one edit, and exactly one WAL is live.
6. **Compaction policy, written down: size-tiered full compaction.** A k-way merge. **A tombstone may be dropped only when the compaction includes every older SSTable that could hold its key.** Full compaction satisfies this; partial compaction doesn't. State the rule in the code.
7. **The commit protocol for any structural change** (flush or compaction), in this exact order: sync the new files, sync the directory, append and sync the manifest edit, delete obsolete files, sync the directory. Settled in C3-3: new files get their final names at once, with no temporaries and no `rename`. The manifest is the authority, so a half-written file the edit never named is an orphan whatever its name, and the rename would buy nothing. The one rename is creating the database: `MANIFEST.tmp` to `MANIFEST`, since before the first manifest nothing else can be the commit.
8. **Recovery against the filesystem.** The directory listing is not authority: temporary and orphan files that the manifest doesn't name are ignored and safely removed during recovery. Settled in C3-3: orphans are removed last, once every live file has opened, so a refused open changes nothing; only names ferrite gives its files count, so other files are never touched.

**Exercises** (decided 15 Dec): C3-1, the SSTable format (step 1, and the search inside a table from step 2). C3-2, the manifest (step 4, with the `log/` module that the WAL and the manifest share). C3-3, flush, WAL generations and the read path (steps 2, 3, 5, 7 and 8). C3-4, compaction and the demo (step 6).

**Rust notes:**

- Index search is `partition_point`.
- The k-way merge is a `BinaryHeap` of `Reverse(...)` entries, ordered by key and then newest sequence first, so a key's newest version wins.
- The manifest's in-memory state should be plain data you can compare with `==` after a replay, like the memtable.

**Traps:**

- Ordering reads by file time instead of sequence number.
- Dropping a tombstone during a partial compaction: a resurrected key.
- Deleting the old WAL or SSTable *before* the manifest edit is synced: a crash leaves the live set pointing at a deleted file.
- Forgetting the directory sync after a `rename`: the rename itself isn't durable.

**Done when:** you can trace a `get` through the memtable and the SSTables by sequence; you can explain read, write and space amplification; flush, rotation and compaction each commit through the manifest and survive a crash at any step.

**Demo:** write past the memtable limit, watch SSTables and the manifest grow, trigger a compaction, check reads stay correct, then crash *mid-compaction* and reopen. The manifest names a consistent file set; nothing is lost or resurrected.

---

## C4: Deterministic simulation testing

**Goal:** a second `Storage` that injects faults from a single seed, a reference model of what the caller was told, and a harness that finds a real durability bug and replays it bit for bit.

The technique comes from FoundationDB and TigerBeetle. It shapes ferrite's testing, not its storage design.

**Read before:**

- Will Wilson, "Testing Distributed Systems w/ Deterministic Simulation" (Strange Loop 2014): the FoundationDB talk that started it.
- TigerBeetle, [`docs/TIGER_STYLE.md`](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md), for the testing philosophy; and one talk on its simulator (the VOPR). Note the loop: seed, workload, fault, assert, replay.
- Re-read the contract at the top of this file. The simulator must **obey** it.

**Steps:**

1. **`SimulatedStorage`:** the second implementation of `Storage`. It keeps, per file, the durable bytes and the writes not yet synced. Every nondeterministic choice (whether a fault happens, how much of a write survives, where the crash lands) comes from one **seeded PRNG**. The same seed gives the same run.
2. **Fault injection that obeys the fault model:**
   - Tear writes: keep only the first N bytes.
   - Drop and reorder **unsynced** writes, including keeping block K+1 of an operation while losing block K. Recovery must reopen cleanly.
   - **Fail** a sync with an error. A sync that *returns success* **keeps its data**; reporting success and then discarding makes durability impossible by construction, and the "bug" would be in the simulator.
   - Fail a sync the way ext4 and XFS do (Rebello et al.): the unsynced bytes stay readable, as if in a page marked clean, until a crash drops them. A reopen before the crash must not turn them into an answer that later changes.
   - Crash at any point between `Storage` calls: at call N, every later call fails, the harness drops the engine, applies a power loss to the unsynced writes, and reopens.
3. **The reference model** tracks three states per operation: `submitted`, `durable` (its sync succeeded) and `acknowledged` (the caller got `Ok`). A crash can land between durable and acknowledged.
4. **Assertions after crash and recovery:**
   - Every acknowledged operation is reflected.
   - The final in-flight operation may be present or absent.
   - An operation whose sync failed also counts as in flight, and the engine refused every write after it until reopen.
   - No operation that was never submitted appears.
   - No torn record is loaded.
5. **The harness loop:** for each seed, a random workload, a random crash, recovery, then the assertions. A failing seed replays identically, so you debug deterministically.

**Rust notes:**

- Write the PRNG by hand.
- Nothing in the engine or the simulator may iterate a `HashMap`, read a clock, or start a thread; `SimulatedStorage::list` returns sorted names, like the real one.
- A test can run the same seed twice and compare the two traces to check determinism itself.

**Traps:**

- A simulator that reports sync success but discards data.
- Hidden nondeterminism (`HashMap` order, time, addresses) leaking into behavior: seeds stop reproducing.
- Asserting that the in-flight operation *must* be present. It may be absent.

**Done when:** you've found and fixed at least one real durability bug *through the simulator*; the simulator honors the fault model; you can explain why deterministic replay makes storage bugs tractable.

**Demo:** `ferrite simulate --seed 12345` runs a full crash and recovery lifecycle. A deliberately injected durability bug is caught by some seed, printed, and reproduced bit for bit on a rerun.

---

## C5: One axis, measured honestly

**Goal:** choose **one** axis, specialize hard, and measure it **apples to apples**: identical durability settings and a written workload definition. "Beats SQLite" is marketing; "equal-durability throughput on workload X" is an acceptance criterion.

**Read before:**

- CS:APP, ch. 5 (Optimizing Program Performance).
- SQLite's documentation of `PRAGMA synchronous` and `PRAGMA fullfsync`.
- Re-read your chosen axis below.

**Pick exactly one:**

- **Throughput:** group commit, one sync amortized over many operations.
  - Each batch is **one logical WAL record** (a write batch, as in LevelDB), so recovery still sees at most one unsynced operation.
  - Report operations per second against `sqlite3` configured for the *same* durability: `synchronous=FULL` for both, and on macOS also `PRAGMA fullfsync=ON` to match `F_FULLFSYNC`.
  - Acceptance: an equal-durability benchmark with the configuration and the workload spelled out, showing where you win, where you lose, and why.
- **Crash-safety hardening:** checksums on every SSTable data block and torn-write detection.
  - Acceptance: a reproducible seeded-fault report over 100,000 crashes with zero invariant violations.
- **Range queries:** an ordered merge iterator over the memtable and the SSTables behind `scan from..to`.
  - Acceptance: model-based correctness tests, plus a defined scan benchmark against SQLite over identical data and ranges.

The other two are out of scope once you pick. Don't half-build all three.

**Rust notes:**

- Benchmark release builds only.
- The benchmark binary is the one place a clock (`Instant`) is allowed.
- For range queries, the memtable side is `BTreeMap::range`.

**Done when:** the chosen axis's acceptance criterion is met, and you can explain the measurement honestly, including where you lose.

---

## Polish (one session)

- **The README** already states the architecture and the contract. Bring it up to date with what was actually built.
- **`FORMAT.md`:** the on-disk format, covering file headers, the WAL and manifest framing, and the SSTable layout.
- **How to run the simulator.**
- **The one benchmark from C5**, with its configuration and workload.
- **`notes/`:** after watching or reading one more talk on deterministic simulation testing, write five lines there on what you understand now that you didn't before C4.

---

## Wiring: ferrite under the authorization server

**Goal:** the token store of [the OAuth 2 authorization server](https://github.com/zuhaib786/oauth2-in-action-rust), today an append-only `database.jsonl`, runs on ferrite, and the server's acceptance tests pass.

**Steps:**

1. **The key layout**, sketched before C3 and fixed here:
   - `token/<jti>` holds the token record;
   - index keys like `grant/<id>/<jti>` let revocation find every token of a grant with a prefix scan.
2. **Atomic multi-key writes.** Issuing a token writes its record and its index key together. That needs a write batch as one logical WAL record. It's C5's throughput work; if C5 went another way, build a minimal batch here.
3. **Prefix scans** for revocation. That is C5's range-query work; if C5 went another way, build a minimal scan here.
4. **Sync engine, async server.** One thread owns the engine. Handlers send it requests over a channel and await each reply on a `tokio::sync::oneshot`. That keeps the engine single-threaded and keeps a `MutexGuard` from ever being held across an `.await`. ferrite itself stays free of tokio.
5. **Replace the server's `Db`** with a ferrite-backed store behind the same calls.

**Done when:** the server's acceptance tests pass on ferrite. Also, a `kill -9` of the server mid-run, followed by a restart, leaves every issued token valid and every revoked token revoked.

---

## Not built

Deliberately out of scope. If one turns out to be needed, the engine will say so; build it then.

- **Not a server:** no network server (the engine stays embedded), no SQL or other query language.
- **No database features:** no MVCC or multi-statement transactions (a write batch is the most there is), no secondary indexes (the wiring writes its index keys by hand), no B-tree storage (LSM only).
- **No optimizations:** no block compression, no bloom filters, no background compaction or other threads in the engine, no async.
- **No replication** or consensus.
- **Nothing outside std:** no third-party crates, no `unsafe`.

## Where it came from

- **The Zig plan.** ferrite began as `lzdb`, the capstone of a Zig learning plan whose six fundamentals sprints were done in June 2026. C1 got as far as the storage interface and file headers in Zig.
- **The move to Rust.** On 2026-12-04 the engine moved to Rust, to become the token store of the OAuth 2 authorization server written in Rust.
- **The rename.** It was renamed ferrite on 2026-12-06.
- **What changed in this rewrite:**
  - the Zig names became Rust ones, and std's behavior was checked where the contract depends on it;
  - the memtable became a `BTreeMap`;
  - the Rust traps were added, along with the C1 crash harness and the wiring section;
  - the reading list now cites primary sources;
  - days became sessions;
  - the design itself is unchanged.
