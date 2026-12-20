# 9. The Write-Ahead Log, and Putting It All Together

> **New word?** Every technical term in these chapters is explained in the
> [glossary](glossary.md).

Sources: [`src/wal.rs`](../src/wal.rs), [`src/snapshot.rs`](../src/snapshot.rs),
[`examples/pipeline.rs`](../examples/pipeline.rs), [`examples/checkpoint.rs`](../examples/checkpoint.rs)

[Chapter 8](08-ring-buffer.md) built the queue that feeds the engine. This
chapter adds the second building block, the **write-ahead log**, which lets a
crashed engine rebuild its book (9.1 to 9.6). Then 9.7 wires the ring buffer, the
log and the engine into one complete program, and 9.8 adds checkpoints, so that
recovery does not have to replay the log from its first request.

## 9.1 Why log at all?

If the process crashes, the order book in memory is gone. How do we get it back?

A neat trick: the engine is **deterministic**. It has no clock, its one source of
randomness (the hash seed, chapter 5) never affects a result, and its state is a
pure function of the requests it has received **and the capacity and tick
count it was built with**. So **the same sequence of requests, fed to an engine
built the same way, always produces exactly the same book**. Therefore we do not need to
save the book; we only need to save the **requests**, in order, and replay them
into a fresh engine. This is called *event sourcing* (here, *input* sourcing).

```text
   requests:   new(1) new(2) cancel(1) reduce(2) ...   ---> append to disk, in order
                                                              |
   crash! book lost                                           v
   restart:    Engine::new(capacity)  <-------  read the log, feed each request back in
```

The capacity and the tick count matter as much as the requests, so the log
records them in its header (9.2), and the library's `replay` builds the engine
with exactly those. Risk limits are inputs too, but they can change during the
day, so they are logged as requests of their own.

"Write-ahead" means: **log the request first, then apply it.** If we crash right
after logging, replay re-applies the request; if we had applied it first and
crashed before logging, we would lose it.

## 9.2 The record format

A log file is a 32-byte **header** followed by fixed-size, 40-byte **records**.
Every integer is written explicitly in little-endian byte order, so a log is
portable across machines and contains no padding.

The header identifies the file and its format:

| Offset | Size | Field |
|-------:|-----:|---|
| 0 | 8 | magic `b"MEWALOG\0"` |
| 8 | 4 | format version (`6`; versions `1` to `5` are still read) |
| 12 | 4 | record size in bytes (`40`) |
| 16 | 4 | engine capacity the log was written for |
| 20 | 4 | engine tick count |
| 24 | 8 | checksum of header bytes `0..24` |

Capacity and tick count already fit in `u32`, so narrowing these fields leaves
room for a checksum without growing the header. A flipped bit in either field
must be caught: replay with a different capacity or tick count could produce a
different book even when every record is intact. An invalid header returns
`InvalidData` before replay emits events or `open_append` modifies the log.

Versions 1 to 5 used 8-byte fields at offsets 16 (capacity) and 24 (tick count),
with no header checksum. Those older headers are still read: capacity `0` means
"unknown", and tick count `0` means the default 4096.

Each record describes one request:

| Offset | Size | Field |
|-------:|-----:|---|
| 0 | 1 | kind: `1` = new order, `2` = cancel, `3` = reduce, `4` = cancel an account's orders, `5` = cancel all orders, `6` = set the risk limits (`0` is never valid) |
| 1 | 1 | side: `0` = buy, `1` = sell |
| 2 | 1 | order type: `0` = limit, `1` = immediate-or-cancel, `2` = market, `3` = post-only |
| 3 | 1 | self-trade prevention: `0` = allow, `1` = cancel resting, `2` = cancel incoming, `3` = cancel both |
| 4 | 4 | price tick |
| 8 | 8 | order id |
| 16 | 8 | quantity; for a reduce, how much to remove |
| 24 | 8 | caller-provided sequence number |
| 32 | 4 | checksum of bytes `0..32`, and of the account when it is not zero |
| 36 | 4 | account (of a new order, or the account a kind `4` record cancels) |

A field that a kind does not use is zero: a cancel has no side, price or
account, a mass cancel no order id.

A risk limits record (kind `6`) reuses the order fields: the quantity is the
maximum order quantity, the price tick is the price band, and the side byte says
whether there is a band at all (`1`) or not (`0`).

**Six versions.** The format changed five times. Version 1 had no order type and
no reduce records; version 2 added those, but had no self-trade prevention, no
account and no mass cancels; version 3 added those, but did not record the engine
capacity; version 4 recorded it, but not the tick count, and had no risk limits.
Version 5 added those; version 6 checksums the header.
In the older versions the bytes for the missing fields were reserved, and always
zero, and zero means "limit", "allow", "account 0", "capacity unknown" and "4096
ticks". So **every older record is also a valid version 6 record**, and all six
versions are read.

The reverse is not true: an old reader would ignore the new bytes and replay, say,
an immediate-or-cancel order as a limit order, or every order for account 0,
leaving a different book. That is why the version number exists: `open_append`
rewrites an older header to version 6 (and flushes it) before it appends
anything, and an old reader then refuses the file instead of misreading it. The
same rewrite records the capacity and tick count of the engine `open_append` was
given, so from then on the log knows them and protects them with its header
checksum. Records keep the same offsets and encoding during this upgrade.

Here are the 40 real bytes that `encode` produces for
`WalRecord::new_order(6, Side::Buy, 102, 14, 5)`, which is order `#6` from the
worked example, logged as the sixth request (sequence 5). Each row is 8 bytes,
written in hexadecimal:

```text
 offset  bytes                     meaning
 ------  ------------------------  ---------------------------------------------
   0     01 00 00 00 66 00 00 00   kind 1 (new order), side 0 (buy), type 0 (limit),
                                   self-trades allowed, price tick 0x66 = 102
   8     06 00 00 00 00 00 00 00   order id 6
  16     0e 00 00 00 00 00 00 00   quantity 0x0e = 14
  24     05 00 00 00 00 00 00 00   sequence 5
  32     16 08 01 21 00 00 00 00   checksum 0x21010816, then account 0
```

**Little-endian** means the *lowest* byte comes first. That is why the price 102
(`0x00000066`) is stored as `66 00 00 00`, and why the checksum `16 08 01 21` is
read backwards as `0x21010816`. Writing every field this way, instead of copying
the struct's memory, is what makes the bytes identical on every machine.

In memory a record is an ordinary Rust struct with typed fields; only `encode`
and `decode` know the byte layout:

```rust
pub struct WalRecord {
    pub kind: WalRecordKind,   // NewOrder, Cancel, Reduce, CancelAccount, CancelAll,
                               // SetRiskLimits
    pub side: Side,            // the zero value (Buy, Limit, Allow, 0) when unused
    pub order_type: OrderType,
    pub self_trade_prevention: SelfTradePrevention,
    pub account: u32,
    pub order_id: u64,
    pub price_tick: u32,
    pub qty: u64,              // the reduction for Reduce
    pub sequence: u64,         // caller-supplied
}

pub fn encode(&self) -> [u8; WAL_RECORD_SIZE] {
    let mut out = [0u8; WAL_RECORD_SIZE];
    out[0] = self.kind as u8;
    out[1] = match self.side { Side::Buy => 0, Side::Sell => 1 };
    out[2] = match self.order_type {
        OrderType::Limit => 0, OrderType::ImmediateOrCancel => 1,
        OrderType::Market => 2, OrderType::PostOnly => 3,
    };
    out[3] = /* the self-trade prevention mode, 0 to 3, the same way */;
    out[4..8].copy_from_slice(&self.price_tick.to_le_bytes());
    out[8..16].copy_from_slice(&self.order_id.to_le_bytes());
    out[16..24].copy_from_slice(&self.qty.to_le_bytes());
    out[24..32].copy_from_slice(&self.sequence.to_le_bytes());
    out[36..40].copy_from_slice(&self.account.to_le_bytes());
    let checksum = checksum(&out);                 // reads 0..32 and 36..40
    out[32..36].copy_from_slice(&checksum.to_le_bytes());
    out
}
```

Why spell out every byte instead of copying the struct's memory? An earlier
version did copy the raw `#[repr(C)]` struct, and it is worth knowing what that
cost:

- **Not portable.** The bytes followed the machine's endianness and alignment
  rules, so a log written on one architecture might not replay on another.
- **Uninitialised padding.** The compiler inserted 4 invisible padding bytes into
  the struct. Copying them out read uninitialised memory (undefined behaviour,
  strictly speaking), and two identical requests could produce different bytes.
- **No checksum possible.** A checksum over bytes that include random padding
  is meaningless.

`decode` reverses `encode` and **validates** as it goes, returning a
`WalDecodeError` for an unknown kind (`0` marks space that was never written), an
unknown side, order type or self-trade prevention mode, or a **checksum
mismatch**. The checksum folds the four 8-byte words of the record (bytes `0..32`)
through the SplitMix64 mixer from chapter 5, then squeezes the 64-bit result into
32 bits.

The account, in bytes `36..40`, joins the checksum as a **fifth word, but only
when it is not zero**. That rule looks odd until you see what it buys: in
versions 1 and 2 those bytes were reserved and always zero, so a record for
account 0 keeps exactly the checksum it always had, and old records stay valid
without being rewritten. The unit test
`a_record_for_account_zero_keeps_its_version_2_bytes` pins the bytes shown above.
A damaged account is still caught: if a flipped bit makes it non-zero, the fifth
word appears; if it makes it zero, the fifth word disappears; either way the
checksum no longer matches.

Some honest limits:

- **It is very likely, not certain, to catch damage.** Two different records can
  share a 32-bit checksum (about a 1 in 4 billion chance for random damage). The
  unit test `decode_rejects_zeroed_and_corrupted_records` flips every single bit
  of a record, all 40 bytes, one at a time, for an account of zero and one that is
  not, and checks that each flip is caught.
- **It is not a cryptographic MAC** (message authentication code: a checksum
  that needs a secret key to compute), so anyone who can edit the file can also
  recompute a matching checksum.

Why not the CRC32 you may know from zip files or Ethernet? The standard library
has none, and this crate keeps its dependencies to `memmap2`. A real system would
likely use CRC32C, which many CPUs compute in hardware.

Fixed-size records give two big wins: **appending needs no serialization buffer**
(encode 40 bytes and copy them) and **record *i* starts at byte `32 + i × 40`**,
so you can seek straight to it.

Constructors: `WalRecord::new_order(id, side, tick, qty, sequence)` for a limit
order, `WalRecord::submit(order, sequence)` for any `NewOrder`,
`WalRecord::cancel(id, sequence)`, `WalRecord::reduce(id, reduce_by, sequence)`,
`WalRecord::cancel_account(account, sequence)` and `WalRecord::cancel_all(sequence)`
(the unused fields are zeroed). `record.order()` turns a new-order record back
into the `NewOrder` it logged, ready for `submit_order`.

**What is `sequence` for?** The engine never looks at it; it is a number *you*
choose, normally 0, 1, 2, ... in the order requests are logged (the program in 9.7
does exactly that). It is not the engine's own `sequence` counter from chapter 6.
Because it goes up by one per record, it lets you:

- **detect gaps**: if record 41 is followed by record 43, something is missing
  or damaged (exercise 20 in [chapter 11](11-limitations-and-exercises.md) builds
  on this);
- **name a request** outside the log, for example to remember "events have been
  published up to request 41" (see *What about the events?* in 9.5).

## 9.3 Memory-mapped files in one minute

Normally, writing to a file means a system call (`write`) per record. A
**memory-mapped file** asks the operating system to make the file's bytes appear
as ordinary memory in your process. Writing to that memory is then a plain
`memcpy`; the OS writes the dirty pages to disk later.

```text
   your process memory                 the OS                    disk
  +---------------------+        +---------------+         +-----------+
  | &mut [u8] (the map) | <----> |  page cache   | ------> | orders.wal|
  +---------------------+  memcpy +---------------+  later  +-----------+
```

This crate uses the `memmap2` crate for it. Appending a record is therefore just:

```rust
let start = self.next_offset;
self.mapping()[start..start + WAL_RECORD_SIZE].copy_from_slice(&record.encode());
self.next_offset += WAL_RECORD_SIZE;
```

Mapping is used **only for appending**, where it pays off. Reading a log for
replay (`read_all`) and scanning it in `open_append` use plain file I/O instead:
both read every byte once anyway, and a copy cannot race a writer the way a
second mapping of the same file could (9.5).

## 9.4 The writer's lifecycle

```mermaid
flowchart TD
    A["WalWriter::create(path, &engine, capacity_records)"] --> B["lock path.lock (fails if another writer holds it)<br/>create a NEW file (fails if it exists)<br/>set_len(32 + capacity × 40), map it<br/>write the header and flush it"]
    O["WalWriter::open_append(path, &engine, spare_records)"] --> P["lock path.lock<br/>read the file, validate the header against the engine<br/>truncate after the last valid record<br/>set_len for the spare room, map it"]
    B --> C["append(record)"]
    P --> C
    C --> D{"next_offset + 40<br/>> capacity_bytes?"}
    D -- no --> E["copy 40 bytes into the map<br/>next_offset += 40"]
    D -- yes --> F["grow(): double the file size<br/>and map it again"]
    F --> E
    E --> C
    E --> G["flush(): write dirty pages to disk<br/>(blocking)"]
    G --> C
    E --> H["finalize(self): flush, unmap,<br/>truncate to next_offset, sync the file"]
    H --> I["the writer is gone:<br/>appending is a compile error"]
```

```text
   after create(path, &engine, 4):    [ header ][ zero ][ zero ][ zero ][ zero ]   room for 4 records
   after 3 appends:                   [ header ][ rec0 ][ rec1 ][ rec2 ][ zero ]   next_offset = 32 + 3 × 40 = 152
   after the 5th append (grow):       [ header ][ rec0 .. rec4 ][ zero ... ]       file doubled: 192 -> 384 bytes
   after finalize():                  [ header ][ rec0 .. rec4 ]                   32 + 5 × 40 = 232 bytes
```

- **`create` refuses to overwrite.** It opens the file with `create_new`, so an
  existing path fails with `AlreadyExists`. A restart can therefore never erase
  the log it is supposed to replay; use `open_append` to continue one, or delete
  the file on purpose.
- **Both take the engine.** `create` writes its capacity and tick count into the
  header. `open_append` checks them: if the header records another capacity or
  tick count, it fails with `InvalidInput` before touching the file, because
  continuing the log for a different engine would make it unreplayable.
- **One writer at a time.** Both constructors first take an exclusive lock
  (`File::try_lock`) on a small companion file, `path.lock`, and hold it for the
  writer's whole life; a second writer gets `WouldBlock` instead of truncating
  the log under the first one's map. The operating system releases the lock when
  the writer is dropped or its process dies, so a crash never leaves the log
  locked. Why a separate file? On Windows a lock is *mandatory*: a lock on the
  log itself would stop `read_all` from reading a live log, which the next
  section promises is safe. (The lock file stays on disk; it is empty.)
- **Pre-sizing** means the common case makes no system call on append (the
  first write to each new page of the map can still cause a page fault).
- **Growth** doubles the file (by at most 1 GiB at a time) and remaps it. That is a syscall-heavy slow path,
  a latency spike, so pick `capacity_records` large enough for your volume.
- **`flush()` is a blocking durability barrier**, not a hint. `memmap2` calls
  `msync(MS_SYNC)` on Unix, and `FlushViewOfFile` followed by `FlushFileBuffers`
  on Windows, and returns when the OS reports the data written. That is far too
  slow to call after every record; how often to call it (per batch, per
  second...) is your durability policy.
- **`finalize(self)` consumes the writer.** It flushes, **unmaps the file, then
  truncates it** to the bytes actually written, and syncs the file, so the file
  holds exactly the header plus every record. Because it takes `self` by value,
  "append after finalize" is not a runtime error but a **compile error**: the
  same idea as the ring buffer's handles. Dropping a writer runs the same steps
  but has to ignore errors; call `finalize` when you need to see them.
- The order "unmap, then truncate" matters: Windows refuses to shrink a file
  that still has a mapped view open (see the note in 9.6).

## 9.5 Reading and replaying

```rust
pub fn read<P: AsRef<Path>>(path: P) -> io::Result<WalContents>   // capacity + records
pub fn read_all<P: AsRef<Path>>(path: P) -> io::Result<Vec<WalRecord>>  // just the records
```

`read` reads the whole file, checks the header (wrong magic, version or record
size is `ErrorKind::InvalidData`), then decodes records **until the first one that
fails validation**: the zero-filled preallocated tail a crash leaves behind, a
torn final write, or a partial record. It returns a `WalContents`: the engine
capacity from the header (`None` for a log that predates version 4), its tick
count (4096 for a log that predates version 5), and a `Vec` of
typed records.

Turning a record back into an engine call is the job of `WalRecord::apply_to`,
a plain `match` with nothing left to check:

```rust
pub fn apply_to<S: EventSink + ?Sized>(&self, engine: &mut Engine, sink: &mut S) {
    match self.kind {
        WalRecordKind::NewOrder => engine.submit_order(self.order(), sink),
        WalRecordKind::Cancel => { engine.cancel_order(self.order_id, sink); }
        WalRecordKind::Reduce => { engine.reduce_order(self.order_id, self.qty, sink); }
        WalRecordKind::CancelAccount => { engine.cancel_account(self.account, sink); }
        WalRecordKind::CancelAll => { engine.cancel_all(sink); }
        WalRecordKind::SetRiskLimits => engine.set_risk_limits(self.risk_limits()),
    }
}
```

The live loop should apply each request with `apply_to` too, right after logging
it: then the live run and a replay make exactly the same calls, by construction.
And `replay` does the whole recovery in one call:

```rust
let engine = replay(&path, &mut events)?;  // Engine::with_ticks(recorded capacity
                                           // and tick count), then
                                           // apply_to for every record, in order
```

It refuses (with `InvalidData`) a log that does not record its capacity, rather
than guess; for such an old log, `read` it and replay into an engine you build.

`read_all` uses plain I/O (`std::fs::read`), not a mapping. That makes it safe to
call even while a writer is appending to the same file: it gets a copy, and at
worst that copy ends in a half-written record, which fails its checksum and ends
the log.

**Restarting after a crash** is one call:

```rust
let (engine, wal) = WalWriter::recover(&path, 16_384, &mut events)?;
```

It takes the log's lock, reads the file once, and then does what `replay` and
`open_append` do:

1. It replays the log: it builds a fresh `Engine` **with the capacity and tick
   count the log records** and applies every valid record.
2. It continues the same log: it stops at the same first invalid record,
   discards everything after it, and appends from there.

Only then start accepting new requests.

> [!WARNING]
> **Do not restart with `replay` followed by `open_append`.** They read the file
> twice, and only the second read holds the lock. An earlier instance that is
> still shutting down can append a record between the two; the new writer then
> continues after a request its engine never applied, and the next recovery
> builds another book. Nothing reports it. `recover` reads once, under the lock,
> so the engine has applied exactly the `wal.len()` records the writer continues
> after. Plain `replay` is for a replica or an audit, which never write.

Here is what the file looks like at each step, for a writer that crashed while
writing its fourth record:

```text
 after the crash:
   [ header ][ rec 0 ][ rec 1 ][ rec 2 ][ rec 3: torn ][ 00 00 00 ... preallocated, never written ]
                                         ^ checksum fails

 replay:        header OK, rec 0, rec 1, rec 2 are valid; rec 3 fails -> stop.
                Applies those 3 records to an engine built as the header says.

 open_append:   finds the same first invalid record, cuts the file there,
                and grows it again with fresh zeros:
   [ header ][ rec 0 ][ rec 1 ][ rec 2 ][ 00 00 00 ... room for new records ]
                                         ^ the next append writes here
```

The torn record is lost. If the crash interrupted that very append, losing it is
correct: the log is written *ahead*, so the request had not been applied to the
engine yet. After a power loss, though, the lost tail can also hold requests that
*were* applied but not yet flushed to disk; 9.6 explains how `flush` decides
that. The test
`open_append_resumes_after_the_last_valid_record` builds the same situation (a torn
record with stale data after it) and checks that only the valid records survive.

### What about the events?

The log stores **requests**, not events. Replaying it makes the engine emit every
event again: every trade, every fill, from the very first request. That is
useful, and also a trap:

- **Duplicates.** If downstream systems (market data, trade confirmations) already
  received those events before the crash, sending them again would report each
  trade twice. A replay must therefore *not* publish its events, or downstream
  must recognise and ignore repeats.
- **Gaps.** The matching loop logs a request, applies it, and *then* publishes its
  events. A crash between those steps leaves a request that is in the log but
  whose events never left the process.

The usual fix uses the WAL `sequence` number from 9.2. Downstream remembers the
sequence of the last request whose events it has fully processed, say 41. On
restart, the replay throws away the events of requests 0 to 41 and publishes the
events of requests 42 onwards. Because the engine is deterministic, those are
exactly the events the crashed process would have published, down to the
`trade_id` of every trade ([7.2](07-events.md#72-ordering-rules)): a consumer that
only cares about trades can simply skip every `trade_id` it has already seen. This
repository leaves that bookkeeping to you; the program in 9.7 does not publish
events at all.

On the very first start there is no log yet, so a service typically does this:

```rust
let mut wal = match WalWriter::open_append(&path, &engine, 16_384) {
    Ok(wal) => wal,                                    // continue the existing log
    Err(e) if e.kind() == io::ErrorKind::NotFound => {
        WalWriter::create(&path, &engine, 16_384)?     // first start: a new log
    }
    Err(e) => return Err(e),                           // damaged header, another
};                                                     // engine, another writer:
                                                       // needs a human
```

## 9.6 Caveats (read before relying on the WAL)

The log is deliberately small. These are the things it leaves to you:

| Caveat | Consequence |
|---|---|
| `flush()` is blocking and **you** schedule it | Nothing flushes automatically except `finalize`/`Drop`. A *process* crash loses nothing already copied into the map (the OS owns those pages); a power loss or OS crash loses whatever was not flushed. You decide when a request counts as durable. |
| A failed flush is final | After `flush` returns an error, records may be lost even if a later flush succeeds: the OS may already have dropped the pages it could not write (PostgreSQL's "fsyncgate", 2018). Stop accepting requests and recover by replaying. |
| New files on Unix | A new file's directory entry is durable only after the parent directory is synced, which `create` does not do. A power loss soon after creating a log can lose the whole file. |
| A full disk on Linux | `set_len` grows the file *sparsely*. If the disk is full when a page is first written through the mapping, the kernel stops the process with `SIGBUS` instead of `append` returning an error. |
| `create` is not atomic | A crash before the header reaches the disk leaves a file whose header is all zeros. `open_append` and `read_all` then report `InvalidData`; nothing was logged in it, so it can be deleted. |
| `open_append` stops at the first invalid record | Everything after it is treated as an unfinished tail and discarded. That is right after a crash, but it would also drop valid records that follow a corrupted one. |
| The writer lock is cooperative | The lock on `path.lock` stops a second `WalWriter`, in this or any process. It does not stop other programs from writing to the log itself. |
| Logs older than version 4 do not know their capacity | Until `open_append` continues (and upgrades) such a log, `replay` refuses it, and replaying it with `read` and your own `Engine::new(capacity)` is only right if you pick the capacity it was written with. |
| Nothing forces "log first, then apply" | The ordering is the caller's responsibility (9.7 does it right). |
| The checksum is not a MAC | It catches torn and zeroed records, not deliberate tampering. |

Several of these make good exercises (chapter 11).

> [!NOTE]
> **Why the writer unmaps before truncating.** Windows refuses to shrink a file
> that still has a mapped view open (OS error 1224, "The requested operation
> cannot be performed on a file with a user-mapped section open"). An early
> version called `set_len` while the map was alive; `Drop` ignored the resulting
> error, so on Windows the file silently kept its zero padding and the old,
> unvalidating reader returned extra all-zero records. Today the writer keeps its
> map in an `Option<MmapMut>`, takes it out and drops it, and only then calls
> `set_len`. A crash (when `finalize` never runs) still leaves the zero padding
> in place, and that is fine: readers stop at the first invalid record.

## 9.7 Putting it all together

This complete program ties the three components into one pipeline: a gateway
thread, the ring buffer, the WAL, the engine, and finally a replay that rebuilds
an identical book from the log alone. It is the file
[`examples/pipeline.rs`](../examples/pipeline.rs); run it with:

```sh
cargo run --example pipeline
```

CI compiles and runs it on every push, and the test `tests/docs_sync.rs` fails if
the copy below ever differs from the file, so what you read here is exactly what
runs.

```rust
//! The whole pipeline in one program (chapter 9, section 9.7).
//!
//! A gateway thread pushes requests into an SPSC ring buffer. The matching
//! thread logs each request to the write-ahead log *before* applying it to the
//! engine. Finally a replica engine is rebuilt from the log alone and must end
//! in exactly the same state.
//!
//! Run it with `cargo run --example pipeline`.

use std::thread;

use matching_engine::ringbuffer::spsc_channel;
use matching_engine::wal::{replay, WalRecord, WalWriter};
use matching_engine::{Engine, Event, Side};

/// What the gateway thread sends to the matching thread.
#[derive(Clone, Copy)]
enum Command {
    New {
        id: u64,
        side: Side,
        tick: u32,
        qty: u64,
    },
    Cancel {
        id: u64,
    },
}

fn main() -> std::io::Result<()> {
    const N: u64 = 10_000;
    // The log records the engine's capacity, and refuses to be continued
    // for an engine of another.
    const CAPACITY: usize = 50_000;
    let (mut producer, mut consumer) = spsc_channel::<Command>(1024);

    // Gateway: the only producer. `producer` is dropped when the thread
    // ends, which tells the consumer that no more commands will come.
    let gateway = thread::spawn(move || {
        for id in 1..=N {
            let mut cmd = if id % 5 == 0 {
                Command::Cancel { id: id - 1 }
            } else {
                let side = if id % 2 == 0 { Side::Buy } else { Side::Sell };
                Command::New {
                    id,
                    side,
                    tick: 1000 + (id % 7) as u32,
                    qty: 1 + id % 3,
                }
            };
            // `push` hands the value back when the queue is full: retry,
            // unless the matching thread is gone. Then nothing will ever
            // make room, so stop instead of spinning forever.
            while let Err(back) = producer.push(cmd) {
                if producer.is_disconnected() {
                    return;
                }
                cmd = back;
                std::hint::spin_loop();
            }
        }
    });

    // This demo always starts a fresh log. `WalWriter::create` refuses to
    // overwrite an existing file, so an old one is deleted on purpose.
    let path = std::env::temp_dir().join("matching_engine_pipeline.wal");
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let mut engine = Engine::new(CAPACITY);
    let mut wal = WalWriter::create(&path, &engine, 16_384)?;
    let mut events = Vec::new(); // one sink, reused for every call
    let mut sequence = 0;
    loop {
        let Some(cmd) = consumer.pop() else {
            if consumer.is_disconnected() {
                break; // the gateway is gone and the queue is drained
            }
            std::hint::spin_loop();
            continue;
        };
        let record = match cmd {
            Command::New {
                id,
                side,
                tick,
                qty,
            } => WalRecord::new_order(id, side, tick, qty, sequence),
            Command::Cancel { id } => WalRecord::cancel(id, sequence),
        };
        sequence += 1;
        // 1. Write-ahead: log the request BEFORE applying it.
        wal.append(record)?;
        // 2. Apply it to the book, exactly as a replay will.
        events.clear();
        record.apply_to(&mut engine, &mut events);
        // 3. A real system would publish `events` downstream here.
    }
    gateway.join().expect("gateway thread panicked");
    wal.finalize()?; // flush, trim the preallocated tail, sync

    // Recovery: rebuild the book from the log alone. `replay` builds the
    // replica like the engine the log records and applies every record
    // with `apply_to`, like the loop above. Its events are not needed here.
    let replica = replay(&path, &mut |_: Event| {})?;
    std::fs::remove_file(&path)?;

    assert_eq!(engine.live_order_count(), replica.live_order_count());
    for side in [Side::Buy, Side::Sell] {
        assert_eq!(
            engine.depth_snapshot(side, usize::MAX),
            replica.depth_snapshot(side, usize::MAX)
        );
    }
    println!(
        "replayed {sequence} requests: identical book with {} resting orders",
        replica.live_order_count()
    );
    Ok(())
}
```

What it demonstrates:

- **Decoupling:** the gateway never touches the engine; it only pushes commands.
- **Clean shutdown:** when the gateway thread ends, its `Producer` is dropped, and
  the matching loop stops on `is_disconnected()` once the queue is drained. If the
  gateway panicked, the same thing happens and `join` reports the panic, so
  nothing hangs. It works the other way round too: if the matching loop stops
  early (an `append` error returns from `main`), its `Consumer` is dropped, and
  the gateway's retry loop sees `is_disconnected()` and stops instead of
  spinning forever on a full queue.
- **Ordering:** the WAL append happens *before* the engine call.
- **One code path:** the live run and the replay both go through
  `WalRecord::apply_to`, so they cannot drift apart.
- **Determinism:** a fresh engine built as the log records, fed the
  logged requests, ends in exactly the same state. That is what makes the WAL
  useful for recovery, testing, and audits.

What it deliberately leaves out:

- **It never calls `flush()`** while running; only `finalize` at the end syncs
  the file. So its log survives a crash of the *process* (the operating system
  still holds the written pages and saves them later), but not a power loss or an
  operating-system crash, which can lose everything since the last sync. A real
  service decides when to call `flush`, for example before confirming a request
  to the client (9.6).
- **It never actually crashes**, so the replay reads a cleanly finalized log.
  The exercise in 9.9 makes it crash on purpose.
- **It replays from the very first request.** The next section fixes that.

## 9.8 Checkpoints: replaying less

Replaying the whole log works, but recovery then takes longer the longer the
engine has run: a week of requests is a week of replay. The fix is to save the
**state** now and then, and replay only what came after it.

**A snapshot** is the engine's complete state: its capacity and tick count, its
two counters (accepted orders and trades), its risk limits, and every resting
order in priority order (bids best price first, then asks, oldest first at each
price). It lives in
[`src/snapshot.rs`](../src/snapshot.rs):

```rust
let snapshot = engine.snapshot();               // walks the book; allocates a Vec
let mut copy = Engine::restore(&snapshot)?;     // the same book, the same counters
```

`restore` rests the orders in the listed order, so time priority survives, and
puts the counters back, so the next trade gets the next `trade_id`. The test
`tests/snapshot.rs` checks the strong claim: after a restore, 10,000 more random
requests produce exactly the same events from both engines. `restore` also
refuses (with a `SnapshotError`) a snapshot that no live book could have, such as
a crossed book or a duplicate order id, rather than build a corrupt engine.

**A checkpoint** is a snapshot on disk, plus one number: `next_sequence`, the WAL
sequence number of the first request the snapshot does *not* include. Recovery is
then three lines:

```rust
let checkpoint = read_checkpoint(&checkpoint_path)?;
let mut engine = Engine::restore(&checkpoint.snapshot)?;
replay_from(&log_path, &mut engine, checkpoint.next_sequence, &mut events)?;
```

To carry on writing the log afterwards, replace the last line with
`WalWriter::recover_from(&log_path, &mut engine, checkpoint.next_sequence, spare, &mut events)?`:
it is `replay_from` and `open_append` in one step, under the lock, for the reason
given in 9.5, and it returns the writer.

`replay_from` skips every record before `next_sequence` (the snapshot holds their
effect already), applies the rest with `apply_to`, and refuses an engine whose
capacity or tick count differs from the log's. This relies on the sequence numbers growing by
one per record, as the programs in this chapter number them, so `replay_from`
checks that before it applies anything, and fails with `InvalidData` if the log
cannot continue the checkpoint exactly:

- two records whose sequence numbers do not count up by one (a gap, a repeat, or
  a restart that numbered from 0 again);
- a log that starts *after* `next_sequence`: the requests in between are missing;
- a log that ends *before* `next_sequence - 1`: the checkpoint is ahead of the
  log.

The last one is the subtle one. `write_checkpoint` syncs the checkpoint to disk,
but the log records it includes may still be only in the memory map. After a
power loss the checkpoint survives and the end of the log does not. Recovery
would then restore the right book, but every request logged next would follow a
hole, and the next recovery would skip them or replay a different book. So the
rule is: **flush the log before writing a checkpoint**, so that a checkpoint is
never more durable than the log it continues. `examples/checkpoint.rs` does
exactly that. An empty log is accepted, because that is what a log started right
at a checkpoint holds (exercise 16).

The checkpoint file is written **atomically**, because a half-written checkpoint
would be worse than none: `write_checkpoint` creates a unique
`path.tmp.<pid>.<id>` file, syncs it, renames it over `path`, and on Unix syncs the
directory so the rename itself survives a power loss (Windows has no directory
sync: the rename is atomic there, but a power loss may bring back the older
checkpoint). Overlapping writes use
different temporary files; none can modify a checkpoint another write has
published. A crash at any point leaves either the old checkpoint or the new one;
a leftover temporary file is skipped by future writes.
The file ends with a checksum of everything before it, and `read_checkpoint`
reports a damaged or truncated file as `InvalidData`.

[`examples/checkpoint.rs`](../examples/checkpoint.rs) puts it together: a live
run that writes a checkpoint half-way through its 10,000 requests, then a
recovery that restores it, replays only the second half, and must reach the live
book.

Two things to keep in mind:

- **A snapshot stops the matching thread.** Taking one walks the whole book, so
  take checkpoints between requests, every few minutes or every million
  requests, not on the hot path.
- **The log still grows.** With a checkpoint, the records before
  `next_sequence` are no longer needed for recovery, but nothing deletes them,
  and downstream may still need their *events* (see *What about the events?* in
  9.5: a replay that starts at the checkpoint cannot regenerate earlier events).
  Exercise 16 in chapter 11 starts a new log at each checkpoint.

## 9.9 Try it yourself

Run the WAL tests, the replay and snapshot tests, and the complete programs from
9.7 and 9.8:

```sh
cargo test wal::
cargo test snapshot
cargo test --test wal_replay
cargo run --example pipeline
cargo run --example checkpoint
```

Then simulate a crash. In [`examples/pipeline.rs`](../examples/pipeline.rs), call
`std::process::abort()` inside the matching loop after, say, 5,000 requests, and
run the example. Write a few lines that open the log with `read_all` and count
how many records survived. (Undo the change afterwards: chapter 9 must show the
example exactly as it is in the repository, and `cargo test` checks that.)

**Next:** [10. Testing and performance](10-testing-and-performance.md)
