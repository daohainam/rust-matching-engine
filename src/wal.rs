//! Memory-mapped binary Write-Ahead Log (WAL) for deterministic replay of
//! matching engine requests.
//!
//! Every mutating request (new order, cancel, reduce, mass cancel) is
//! appended as a fixed-size
//! record directly into a memory-mapped file, so appending needs no
//! serialization allocation and records can be located by arithmetic.
//!
//! # File format (version 6)
//!
//! All integers are little-endian and every field is encoded explicitly, so
//! a log is portable across targets and never contains padding bytes.
//!
//! The file starts with a 32-byte header:
//!
//! | Offset | Size | Field                       |
//! |-------:|-----:|-----------------------------|
//! | 0      | 8    | magic `b"MEWALOG\0"`        |
//! | 8      | 4    | format version (`6`)        |
//! | 12     | 4    | record size in bytes (`40`) |
//! | 16     | 4    | engine capacity, see below  |
//! | 20     | 4    | engine tick count, see below |
//! | 24     | 8    | checksum of bytes `0..24`   |
//!
//! The engine capacity and tick count describe the [`Engine`] the log was
//! written for. The capacity decides which orders can rest, the tick count
//! which prices are valid and how far a market order may sweep, so a replay
//! is deterministic only into an engine like that one; recording them lets
//! [`WalWriter::open_append`], [`replay`] and [`replay_from`] check them
//! instead of trusting the caller. Both fit in `u32`, leaving room for a
//! header checksum without changing the header's size. A damaged header is
//! rejected before replay or append can change anything.
//!
//! Versions 1 to 5 used an 8-byte capacity at offset 16 and an 8-byte tick
//! count at offset 24, without a header checksum. In those older headers,
//! capacity `0` means "unknown" and tick count `0` means the default 4096.
//!
//! followed by 40-byte records:
//!
//! | Offset | Size | Field                                          |
//! |-------:|-----:|------------------------------------------------|
//! | 0      | 1    | kind, see below                                |
//! | 1      | 1    | side: `0` = buy, `1` = sell                    |
//! | 2      | 1    | order type, see below                          |
//! | 3      | 1    | self-trade prevention, see below               |
//! | 4      | 4    | price tick                                     |
//! | 8      | 8    | order id                                       |
//! | 16     | 8    | quantity; the reduction for reduce records     |
//! | 24     | 8    | caller-provided sequence number                |
//! | 32     | 4    | checksum                                       |
//! | 36     | 4    | account                                        |
//!
//! Kinds: `1` = new order, `2` = cancel, `3` = reduce, `4` = cancel an
//! account's orders, `5` = cancel all orders, `6` = set the risk limits
//! (quantity = the maximum order quantity, price tick = the price band, and
//! side `1` when a band is set, `0` when not). Order types: `0` = limit,
//! `1` = immediate-or-cancel, `2` = market, `3` = post-only. Self-trade
//! prevention: `0` = allow, `1` = cancel resting, `2` = cancel incoming,
//! `3` = cancel both. A field a kind does not use is zero.
//!
//! The checksum covers bytes `0..32`, and the account as well when it is
//! not zero (skipping a zero account keeps older records valid, see
//! below).
//!
//! Version 1 had no order type, version 2 no self-trade prevention,
//! account or mass cancels, version 3 no engine capacity, and version 4 no
//! tick count or risk limits, and version 5 no header checksum. Their unused
//! bytes were always zero, which
//! reads as "limit", "allow", account 0, "capacity unknown" and 4096 ticks,
//! and a record for account 0 has the same checksum in every version. So
//! every older record is also a valid version 6 record: readers accept all
//! six versions, and [`WalWriter::open_append`] upgrades an older header to
//! version 6, recording the engine's capacity and tick count, before
//! appending, so that an older reader refuses the file instead of
//! misreading a new record.
//!
//! # Crash safety
//!
//! The writer preallocates zero-filled space, and a crash can leave a torn
//! final record, so readers treat the first record that fails validation
//! (an unknown kind, side, order type or self-trade prevention mode, or a
//! checksum mismatch) as the end of the log. The
//! checksum detects torn and zeroed records; it is not a cryptographic MAC.
//! [`WalWriter::open_append`] resumes an existing log after that point.
//!
//! # Durability and its limits
//!
//! Records appended before a successful [`WalWriter::flush`] (or
//! [`WalWriter::finalize`]) have been handed to the storage device, so they
//! survive a process crash and, normally, a power loss. To stay small, this
//! module deliberately leaves these cases to the caller:
//!
//! - **A failed flush is final.** After `flush` returns an error, records may
//!   be lost even if a later flush succeeds: the OS may already have dropped
//!   the pages it could not write. Stop accepting requests and recover by
//!   replaying the log.
//! - **New files on Unix.** A new file's directory entry is durable only once
//!   the parent directory is synced, which [`WalWriter::create`] does not do.
//!   A power loss soon after creating a log can lose the whole file.
//! - **A full disk on Linux.** `set_len` grows the file sparsely. If the disk
//!   is full when a page is first written through the mapping, the kernel
//!   stops the process with `SIGBUS` instead of `append` returning an error.
//! - **`create` is not atomic.** A crash before the header reaches the disk
//!   leaves a file whose header is all zeros. `open_append` and [`read_all`]
//!   then report `InvalidData`; nothing was logged in it, so it can be
//!   deleted.
//! - **Damage in the middle of a log.** `open_append` treats everything after
//!   the first invalid record as an unfinished tail and discards it. That is
//!   right after a crash, but would also drop valid records that follow a
//!   corrupted one.
//!
//! # One writer per log
//!
//! A second writer would corrupt a live log (on Linux, `open_append`
//! truncates the file under the first writer's mapping). So every writer
//! holds an exclusive lock on a small companion file, `<log>.lock` (see
//! [`lock_path`]), for as long as it lives, and [`WalWriter::create`] and
//! [`WalWriter::open_append`] fail with [`io::ErrorKind::WouldBlock`] while
//! another writer holds it. The operating system releases the lock when the
//! writer is dropped or its process dies, so a crash never leaves the log
//! locked. The lock file itself stays on disk; it holds nothing.
//!
//! Why not lock the log itself? On Windows a file lock is *mandatory*: it
//! would stop [`read_all`] from reading a log that a writer is using, which
//! this module promises is safe. The lock is also only a lock between
//! writers that use this module: it does not stop other programs from
//! changing the file.

use memmap2::{MmapMut, MmapOptions};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::bitset::MAX_LADDER_TICKS;
use crate::engine::{Engine, NewOrder, OrderType, RiskLimits, SelfTradePrevention, DEFAULT_TICKS};
use crate::events::EventSink;
use crate::pool::Side;

/// Size in bytes of the file header that precedes the records.
pub const WAL_HEADER_SIZE: usize = 32;
/// Size in bytes of one encoded record.
pub const WAL_RECORD_SIZE: usize = 40;
/// On-disk format version written by this module. Older logs are
/// still read; see the [module docs](self#file-format-version-6).
pub const WAL_FORMAT_VERSION: u32 = 6;

const WAL_MAGIC: [u8; 8] = *b"MEWALOG\0";
/// Bytes of an encoded record that its checksum always covers.
const CHECKSUMMED_LEN: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WalRecordKind {
    /// A request to submit a new order.
    NewOrder = 1,
    /// A request to cancel an existing order.
    Cancel = 2,
    /// A request to lower a resting order's quantity by `qty`.
    Reduce = 3,
    /// A request to cancel every resting order of `account`.
    CancelAccount = 4,
    /// A request to cancel every resting order.
    CancelAll = 5,
    /// A request to replace the engine's risk limits; see
    /// [`WalRecord::risk_limits`].
    SetRiskLimits = 6,
}

/// One logged engine request. See the [module docs](self) for its encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalRecord {
    /// Which engine operation this record replays.
    pub kind: WalRecordKind,
    /// Side of a new order; [`Side::Buy`] for cancellation records.
    pub side: Side,
    /// Type of a new order; [`OrderType::Limit`] for cancellation records.
    pub order_type: OrderType,
    /// Self-trade prevention of a new order;
    /// [`SelfTradePrevention::Allow`] for other records.
    pub self_trade_prevention: SelfTradePrevention,
    /// Account of a new order, or the account a
    /// [`CancelAccount`](WalRecordKind::CancelAccount) record cancels; zero
    /// for other records.
    pub account: u32,
    /// Identifier supplied by the caller.
    pub order_id: u64,
    /// Dense integer price tick; zero for cancellation records.
    pub price_tick: u32,
    /// Requested order quantity, or the reduction for reduce records; zero
    /// for cancellation records.
    pub qty: u64,
    /// Caller-provided sequence number for deterministic request ordering.
    pub sequence: u64,
}

/// Why an encoded record failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalDecodeError {
    /// The kind byte is not a known [`WalRecordKind`]; `0` marks
    /// preallocated space that was never written.
    InvalidKind(u8),
    /// The side byte is neither `0` (buy) nor `1` (sell).
    InvalidSide(u8),
    /// The order type byte is not a known [`OrderType`].
    InvalidOrderType(u8),
    /// The self-trade prevention byte is not a known
    /// [`SelfTradePrevention`] mode.
    InvalidSelfTradePrevention(u8),
    /// The stored checksum does not match the record contents, e.g. after a
    /// torn write.
    ChecksumMismatch,
}

impl std::fmt::Display for WalDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidKind(kind) => write!(f, "invalid WAL record kind {kind}"),
            Self::InvalidSide(side) => write!(f, "invalid WAL record side {side}"),
            Self::InvalidOrderType(order_type) => {
                write!(f, "invalid WAL record order type {order_type}")
            }
            Self::InvalidSelfTradePrevention(mode) => {
                write!(f, "invalid WAL record self-trade prevention {mode}")
            }
            Self::ChecksumMismatch => f.write_str("WAL record checksum mismatch"),
        }
    }
}

impl std::error::Error for WalDecodeError {}

impl WalRecord {
    /// Describes a new limit-order request.
    pub fn new_order(order_id: u64, side: Side, price_tick: u32, qty: u64, sequence: u64) -> Self {
        Self::submit(NewOrder::limit(order_id, side, price_tick, qty), sequence)
    }

    /// Describes a request to submit `order`, of any [`OrderType`].
    pub fn submit(order: NewOrder, sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::NewOrder,
            side: order.side,
            order_type: order.order_type,
            self_trade_prevention: order.self_trade_prevention,
            account: order.account,
            order_id: order.order_id,
            price_tick: order.price_tick,
            qty: order.qty,
            sequence,
        }
    }

    /// The order a [`NewOrder`](WalRecordKind::NewOrder) record submits,
    /// ready for [`Engine::submit_order`](crate::Engine::submit_order).
    /// Meaningless for other kinds of record.
    pub fn order(&self) -> NewOrder {
        NewOrder {
            order_id: self.order_id,
            account: self.account,
            side: self.side,
            order_type: self.order_type,
            price_tick: self.price_tick,
            qty: self.qty,
            self_trade_prevention: self.self_trade_prevention,
        }
    }

    /// Makes the engine call this record logged, sending its events to
    /// `sink`. The live loop and a replay should both apply requests this
    /// way: then they are guaranteed to make exactly the same calls.
    pub fn apply_to<S: EventSink + ?Sized>(&self, engine: &mut Engine, sink: &mut S) {
        match self.kind {
            WalRecordKind::NewOrder => engine.submit_order(self.order(), sink),
            WalRecordKind::Cancel => {
                engine.cancel_order(self.order_id, sink);
            }
            WalRecordKind::Reduce => {
                engine.reduce_order(self.order_id, self.qty, sink);
            }
            WalRecordKind::CancelAccount => {
                engine.cancel_account(self.account, sink);
            }
            WalRecordKind::CancelAll => {
                engine.cancel_all(sink);
            }
            WalRecordKind::SetRiskLimits => engine.set_risk_limits(self.risk_limits()),
        }
    }

    /// Describes a request to lower a resting order's quantity by
    /// `reduce_by`; side, order type and price are not used.
    pub fn reduce(order_id: u64, reduce_by: u64, sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::Reduce,
            qty: reduce_by,
            ..Self::cancel(order_id, sequence)
        }
    }

    /// Describes a request to cancel every resting order of `account`.
    pub fn cancel_account(account: u32, sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::CancelAccount,
            account,
            ..Self::cancel(0, sequence)
        }
    }

    /// Describes a request to cancel every resting order.
    pub fn cancel_all(sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::CancelAll,
            ..Self::cancel(0, sequence)
        }
    }

    /// Describes a request to replace the engine's risk limits.
    pub fn set_risk_limits(limits: RiskLimits, sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::SetRiskLimits,
            // The side byte says whether there is a band at all.
            side: if limits.price_band.is_some() {
                Side::Sell
            } else {
                Side::Buy
            },
            price_tick: limits.price_band.unwrap_or(0),
            qty: limits.max_order_qty,
            ..Self::cancel(0, sequence)
        }
    }

    /// The limits a [`SetRiskLimits`](WalRecordKind::SetRiskLimits) record
    /// sets. Meaningless for other kinds of record.
    pub fn risk_limits(&self) -> RiskLimits {
        RiskLimits {
            max_order_qty: self.qty,
            price_band: (self.side == Side::Sell).then_some(self.price_tick),
        }
    }

    /// Describes a cancellation request; fields not used by cancellation are zeroed.
    pub fn cancel(order_id: u64, sequence: u64) -> Self {
        Self {
            kind: WalRecordKind::Cancel,
            side: Side::Buy,
            order_type: OrderType::Limit,
            self_trade_prevention: SelfTradePrevention::Allow,
            account: 0,
            order_id,
            price_tick: 0,
            qty: 0,
            sequence,
        }
    }

    /// Encodes the record into its fixed little-endian on-disk form.
    pub fn encode(&self) -> [u8; WAL_RECORD_SIZE] {
        let mut out = [0u8; WAL_RECORD_SIZE];
        out[0] = self.kind as u8;
        out[1] = match self.side {
            Side::Buy => 0,
            Side::Sell => 1,
        };
        out[2] = match self.order_type {
            OrderType::Limit => 0,
            OrderType::ImmediateOrCancel => 1,
            OrderType::Market => 2,
            OrderType::PostOnly => 3,
        };
        out[3] = match self.self_trade_prevention {
            SelfTradePrevention::Allow => 0,
            SelfTradePrevention::CancelResting => 1,
            SelfTradePrevention::CancelIncoming => 2,
            SelfTradePrevention::CancelBoth => 3,
        };
        out[4..8].copy_from_slice(&self.price_tick.to_le_bytes());
        out[8..16].copy_from_slice(&self.order_id.to_le_bytes());
        out[16..24].copy_from_slice(&self.qty.to_le_bytes());
        out[24..32].copy_from_slice(&self.sequence.to_le_bytes());
        out[36..40].copy_from_slice(&self.account.to_le_bytes());
        let checksum = checksum(&out);
        out[32..36].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    /// Decodes and validates one on-disk record.
    pub fn decode(bytes: &[u8; WAL_RECORD_SIZE]) -> Result<Self, WalDecodeError> {
        let kind = match bytes[0] {
            1 => WalRecordKind::NewOrder,
            2 => WalRecordKind::Cancel,
            3 => WalRecordKind::Reduce,
            4 => WalRecordKind::CancelAccount,
            5 => WalRecordKind::CancelAll,
            6 => WalRecordKind::SetRiskLimits,
            other => return Err(WalDecodeError::InvalidKind(other)),
        };
        let side = match bytes[1] {
            0 => Side::Buy,
            1 => Side::Sell,
            other => return Err(WalDecodeError::InvalidSide(other)),
        };
        let order_type = match bytes[2] {
            0 => OrderType::Limit,
            1 => OrderType::ImmediateOrCancel,
            2 => OrderType::Market,
            3 => OrderType::PostOnly,
            other => return Err(WalDecodeError::InvalidOrderType(other)),
        };
        let self_trade_prevention = match bytes[3] {
            0 => SelfTradePrevention::Allow,
            1 => SelfTradePrevention::CancelResting,
            2 => SelfTradePrevention::CancelIncoming,
            3 => SelfTradePrevention::CancelBoth,
            other => return Err(WalDecodeError::InvalidSelfTradePrevention(other)),
        };
        if read_u32(bytes, 32) != checksum(bytes) {
            return Err(WalDecodeError::ChecksumMismatch);
        }
        Ok(Self {
            kind,
            side,
            order_type,
            self_trade_prevention,
            account: read_u32(bytes, 36),
            price_tick: read_u32(bytes, 4),
            order_id: read_u64(bytes, 8),
            qty: read_u64(bytes, 16),
            sequence: read_u64(bytes, 24),
        })
    }
}

#[inline]
fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4-byte field"))
}

#[inline]
fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8-byte field"))
}

/// Folds bytes `0..32` of a record, as little-endian words, through the
/// SplitMix64 finalizer, and then the account (bytes `36..40`) as a fifth
/// word, but only when it is not zero. Cheap enough for the append path
/// and sensitive to every covered bit; not a cryptographic MAC.
///
/// Skipping a zero account keeps the checksum of a record for account 0
/// exactly what it was in versions 1 and 2, whose bytes `36..40` were
/// always zero, so older records stay valid. A damaged account is still
/// caught: if it turns zero, or turns non-zero, the fifth word appears or
/// disappears.
fn checksum(record: &[u8; WAL_RECORD_SIZE]) -> u32 {
    let (words, _) = record[..CHECKSUMMED_LEN].as_chunks::<8>();
    let mut folded = words
        .iter()
        .map(|word| u64::from_le_bytes(*word))
        .fold(0u64, |acc, word| mix64(acc ^ word));
    let account = read_u32(record, 36);
    if account != 0 {
        folded = mix64(folded ^ u64::from(account));
    }
    (folded ^ (folded >> 32)) as u32
}

/// The SplitMix64 finalizer: every input bit affects every output bit.
#[inline]
pub(crate) fn mix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

fn encode_header(engine_capacity: usize, tick_count: usize) -> [u8; WAL_HEADER_SIZE] {
    let mut out = [0u8; WAL_HEADER_SIZE];
    out[..8].copy_from_slice(&WAL_MAGIC);
    out[8..12].copy_from_slice(&WAL_FORMAT_VERSION.to_le_bytes());
    out[12..16].copy_from_slice(&(WAL_RECORD_SIZE as u32).to_le_bytes());
    out[16..20].copy_from_slice(
        &u32::try_from(engine_capacity)
            .expect("engine capacity fits in u32")
            .to_le_bytes(),
    );
    out[20..24].copy_from_slice(
        &u32::try_from(tick_count)
            .expect("tick count fits in u32")
            .to_le_bytes(),
    );
    let checksum = header_checksum(&out[..24]);
    out[24..32].copy_from_slice(&checksum.to_le_bytes());
    out
}

/// Protects every header field, including the version and engine dimensions.
fn header_checksum(bytes: &[u8]) -> u64 {
    let (words, _) = bytes.as_chunks::<8>();
    words
        .iter()
        .fold(0, |acc, word| mix64(acc ^ u64::from_le_bytes(*word)))
}

/// The header of a log written for `engine`.
fn header_for(engine: &Engine) -> [u8; WAL_HEADER_SIZE] {
    encode_header(engine.capacity(), engine.tick_count())
}

/// What a valid header says about its log.
struct Header {
    version: u32,
    /// `None` for a log written before the capacity was recorded.
    engine_capacity: Option<usize>,
    /// The engine's tick count; 4096 for a log that predates it.
    tick_count: usize,
}

impl Header {
    /// An empty engine with the capacity and tick count the log records, or
    /// [`io::ErrorKind::InvalidData`] if an older log does not record them.
    fn new_engine(&self) -> io::Result<Engine> {
        let capacity = self.engine_capacity.ok_or_else(|| {
            invalid_data("the log does not record the engine capacity it was written for".into())
        })?;
        if capacity >= u32::MAX as usize {
            return Err(invalid_data(format!(
                "engine capacity {capacity} is too large for an engine"
            )));
        }
        Ok(Engine::with_ticks(capacity, self.tick_count))
    }

    /// Fails with [`io::ErrorKind::InvalidInput`] unless the log was written
    /// for an engine like `engine`. An unknown capacity matches any.
    fn check_engine(&self, engine: &Engine) -> io::Result<()> {
        let capacity_matches = self
            .engine_capacity
            .is_none_or(|capacity| capacity == engine.capacity());
        if capacity_matches && self.tick_count == engine.tick_count() {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "log was written for an engine of capacity {} with {} ticks, \
                 not capacity {} with {} ticks",
                self.engine_capacity
                    .map_or_else(|| "unknown".to_owned(), |c| c.to_string()),
                self.tick_count,
                engine.capacity(),
                engine.tick_count()
            ),
        ))
    }
}

/// Checks the header and returns what it says.
fn validate_header(bytes: &[u8]) -> io::Result<Header> {
    if bytes.len() < WAL_HEADER_SIZE {
        return Err(invalid_data("file is shorter than a WAL header".into()));
    }
    if bytes[..8] != WAL_MAGIC {
        return Err(invalid_data("not a WAL file (bad magic)".into()));
    }
    let version = read_u32(bytes, 8);
    if !(1..=WAL_FORMAT_VERSION).contains(&version) {
        return Err(invalid_data(format!(
            "unsupported WAL format version {version}"
        )));
    }
    let record_size = read_u32(bytes, 12);
    if record_size as usize != WAL_RECORD_SIZE {
        return Err(invalid_data(format!(
            "unexpected WAL record size {record_size}"
        )));
    }
    let (capacity, ticks) = if version == WAL_FORMAT_VERSION {
        if read_u64(bytes, 24) != header_checksum(&bytes[..24]) {
            return Err(invalid_data("WAL header checksum mismatch".into()));
        }
        (
            u64::from(read_u32(bytes, 16)),
            u64::from(read_u32(bytes, 20)),
        )
    } else {
        (read_u64(bytes, 16), read_u64(bytes, 24))
    };
    let engine_capacity = match capacity {
        0 if version < WAL_FORMAT_VERSION => None,
        capacity if (1..u64::from(u32::MAX)).contains(&capacity) => Some(capacity as usize),
        capacity => return Err(invalid_data(format!("invalid engine capacity {capacity}"))),
    };
    let tick_count = match ticks {
        0 if version < WAL_FORMAT_VERSION => DEFAULT_TICKS,
        0 => return Err(invalid_data("invalid tick count 0".into())),
        ticks if ticks <= MAX_LADDER_TICKS as u64 => ticks as usize,
        ticks => return Err(invalid_data(format!("invalid tick count {ticks}"))),
    };
    Ok(Header {
        version,
        engine_capacity,
        tick_count,
    })
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Decodes the records that follow the header, stopping at the first
/// partial or invalid one, which marks the end of the log.
fn valid_records(body: &[u8]) -> impl Iterator<Item = WalRecord> + '_ {
    let (records, _partial_tail) = body.as_chunks::<WAL_RECORD_SIZE>();
    records
        .iter()
        .map_while(|record| WalRecord::decode(record).ok())
}

/// The lock file that guards the log at `path`: the same path with
/// `.lock` appended. See [One writer per log](self#one-writer-per-log).
pub fn lock_path<P: AsRef<Path>>(path: P) -> PathBuf {
    let mut name = path.as_ref().as_os_str().to_owned();
    name.push(".lock");
    name.into()
}

/// Takes the exclusive lock that makes the caller the only writer of the
/// log at `path`, or fails with [`io::ErrorKind::WouldBlock`].
fn lock_log(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(path))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("another writer is using {}", path.display()),
        )),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// The size of a log file with `spare_records` records of room after
/// `next_offset`, or [`io::ErrorKind::InvalidInput`] if it overflows.
fn capacity_bytes(next_offset: usize, spare_records: usize) -> io::Result<usize> {
    spare_records
        .max(1)
        .checked_mul(WAL_RECORD_SIZE)
        .and_then(|bytes| bytes.checked_add(next_offset))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WAL capacity overflows usize"))
}

/// The most a full log grows by in one step (1 GiB).
const MAX_GROWTH_BYTES: usize = 1 << 30;

/// The size a full log of `capacity_bytes` grows to: twice as large, but
/// never more than [`MAX_GROWTH_BYTES`] larger. `None` if it overflows.
///
/// Doubling amortizes remapping: many appends can follow each growth. A
/// file always holds its header and room for one record, so doubling adds
/// room for at least one more. The limit keeps a large log from asking for
/// its whole size again in free disk space to append one record.
fn grown_capacity(capacity_bytes: usize) -> Option<usize> {
    capacity_bytes.checked_add(capacity_bytes.min(MAX_GROWTH_BYTES))
}

/// An existing log, locked for writing and read into memory once: what a
/// restart replays and what its writer continues are the same bytes.
struct LockedLog {
    lock: File,
    file: File,
    header: Header,
    bytes: Vec<u8>,
}

impl LockedLog {
    /// Locks before reading: the truncation in
    /// [`continue_for`](Self::continue_for) must never run under a live
    /// writer's mapping, and no writer may append after the read.
    fn open(path: &Path) -> io::Result<Self> {
        let lock = lock_log(path)?;
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let header = validate_header(&bytes)?;
        Ok(Self {
            lock,
            file,
            header,
            bytes,
        })
    }

    /// Every valid record, in log order.
    fn records(&self) -> impl Iterator<Item = WalRecord> + '_ {
        valid_records(&self.bytes[WAL_HEADER_SIZE..])
    }

    /// Cuts the file after its last valid record and maps it for appending,
    /// upgrading an older header to the current version for `engine`.
    fn continue_for(self, engine: &Engine, spare_records: usize) -> io::Result<WalWriter> {
        let valid_len = WAL_HEADER_SIZE + self.records().count() * WAL_RECORD_SIZE;
        // Truncating (no view is mapped yet, which Windows requires) and then
        // re-extending in `map` zero-fills everything after the valid prefix.
        self.file.set_len(valid_len as u64)?;
        let mut writer = WalWriter::map(self.file, self.lock, valid_len, spare_records)?;
        if self.header.version != WAL_FORMAT_VERSION {
            // Every older record is also valid in the current format, so
            // only the header changes: the version, and the capacity and
            // tick count an older log could not record. It must be durable
            // before a record that an older reader would misread can be.
            writer.mapping()[..WAL_HEADER_SIZE].copy_from_slice(&header_for(engine));
            writer.flush()?;
        }
        Ok(writer)
    }
}

/// Append-only memory-mapped WAL writer.
///
/// The backing file is preallocated and grown (then remapped) only when
/// that space is exhausted. Appending within the mapped capacity writes
/// directly to the mapping; call [`flush`](Self::flush) when the appended
/// records must be durable, and [`finalize`](Self::finalize) when done.
pub struct WalWriter {
    /// Always `Some` while the writer is usable; taken by `finalize`/`Drop`.
    mmap: Option<MmapMut>,
    file: File,
    /// The locked `<log>.lock` file; closing it, when the writer is
    /// dropped, releases the lock.
    _lock: File,
    next_offset: usize,
    capacity_bytes: usize,
}

impl WalWriter {
    /// Creates a new WAL file for `engine`, writes its header (with the
    /// engine's capacity and tick count), and preallocates room for at
    /// least `capacity_records` records.
    ///
    /// Fails with [`io::ErrorKind::AlreadyExists`] if `path` already exists,
    /// so a restart can never erase the log it should replay. Continue an
    /// existing log with [`open_append`](Self::open_append), or delete the
    /// file deliberately before calling `create`.
    ///
    /// Takes the log's lock first, so it also fails with
    /// [`io::ErrorKind::WouldBlock`] while another writer holds it.
    ///
    /// Creation is not atomic: a crash before the header is flushed leaves a
    /// file with a zeroed header, and on Unix the new directory entry is not
    /// synced. See the [module docs](self#durability-and-its-limits).
    pub fn create<P: AsRef<Path>>(
        path: P,
        engine: &Engine,
        capacity_records: usize,
    ) -> io::Result<Self> {
        let path = path.as_ref();
        let lock = lock_log(path)?;
        // Checked before the file exists, so a capacity that cannot be
        // mapped leaves nothing behind.
        capacity_bytes(WAL_HEADER_SIZE, capacity_records)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        let created =
            Self::map(file, lock, WAL_HEADER_SIZE, capacity_records).and_then(|mut writer| {
                writer.mapping()[..WAL_HEADER_SIZE].copy_from_slice(&header_for(engine));
                // The header must be durable before any record can be.
                writer.flush()?;
                Ok(writer)
            });
        if created.is_err() {
            // The file was made by this call and holds no record. Left in
            // place it would make every later `create` fail with
            // `AlreadyExists` and every `open_append` with a bad header. The
            // failed writer is dropped by now, which Windows needs.
            let _ = std::fs::remove_file(path);
        }
        created
    }

    /// Opens an existing WAL to append after its last valid record, with
    /// room for at least `spare_records` more before the file must grow.
    ///
    /// `engine` must be like the engine the log was written for: if the
    /// header records another capacity or tick count, this fails with
    /// [`io::ErrorKind::InvalidInput`] and leaves the file untouched, because
    /// replaying the log into that engine would not reproduce the book.
    /// Any bytes after the last valid record (a torn write or stale data)
    /// are discarded, so they can never be mistaken for records later. That
    /// is right after a crash, but it would also discard valid records that
    /// follow a corrupted one. The whole file is read once, with plain I/O,
    /// to find that record. An older log is upgraded to the current
    /// version first, and `engine`'s capacity and tick count recorded in it
    /// (see the [module docs](self#file-format-version-6)).
    /// While another writer is using the log, this fails with
    /// [`io::ErrorKind::WouldBlock`] before touching it (see
    /// [One writer per log](self#one-writer-per-log)).
    pub fn open_append<P: AsRef<Path>>(
        path: P,
        engine: &Engine,
        spare_records: usize,
    ) -> io::Result<Self> {
        let log = LockedLog::open(path.as_ref())?;
        log.header.check_engine(engine)?;
        log.continue_for(engine, spare_records)
    }

    /// Restarts from the log alone: replays it like [`replay`] and opens it
    /// for appending like [`open_append`](Self::open_append), as one step.
    /// Returns the rebuilt engine and the writer that continues its log.
    ///
    /// Prefer this to calling [`replay`] and then `open_append`. Those read
    /// the file twice, and only the second read holds the log's lock: a
    /// writer that is still shutting down can append a record between the
    /// two, and the new writer would then continue after a request its
    /// engine never applied. Here the lock is taken first and the file is
    /// read once, so the engine has applied exactly the
    /// [`len`](Self::len) records the writer continues after.
    ///
    /// Fails like `open_append` (including [`io::ErrorKind::WouldBlock`]
    /// while another writer is using the log), and like [`replay`] with
    /// [`io::ErrorKind::InvalidData`] if the log does not record its engine
    /// capacity. Nothing is applied to `sink` unless this succeeds.
    pub fn recover<P, S>(path: P, spare_records: usize, sink: &mut S) -> io::Result<(Engine, Self)>
    where
        P: AsRef<Path>,
        S: EventSink + ?Sized,
    {
        let log = LockedLog::open(path.as_ref())?;
        let mut engine = log.header.new_engine()?;
        let records: Vec<WalRecord> = log.records().collect();
        let writer = log.continue_for(&engine, spare_records)?;
        for record in &records {
            record.apply_to(&mut engine, sink);
        }
        Ok((engine, writer))
    }

    /// Restarts from a checkpoint and the log: brings `engine` up to date
    /// like [`replay_from`] and opens the log for appending like
    /// [`open_append`](Self::open_append), as one step. Returns how many
    /// records it applied and the writer that continues the log.
    ///
    /// Like [`recover`](Self::recover), it takes the lock first and reads the
    /// file once. Every check of `replay_from` and `open_append` runs before
    /// anything changes: if this fails, neither `engine` nor the file was
    /// touched.
    pub fn recover_from<P, S>(
        path: P,
        engine: &mut Engine,
        first_sequence: u64,
        spare_records: usize,
        sink: &mut S,
    ) -> io::Result<(usize, Self)>
    where
        P: AsRef<Path>,
        S: EventSink + ?Sized,
    {
        let log = LockedLog::open(path.as_ref())?;
        log.header.check_engine(engine)?;
        check_continuity(log.records(), first_sequence)?;
        let records: Vec<WalRecord> = log
            .records()
            .filter(|record| record.sequence >= first_sequence)
            .collect();
        let writer = log.continue_for(engine, spare_records)?;
        for record in &records {
            record.apply_to(engine, sink);
        }
        Ok((records.len(), writer))
    }

    /// Sizes `file` to hold at least `spare_records` records after
    /// `next_offset` and maps it read-write.
    fn map(file: File, lock: File, next_offset: usize, spare_records: usize) -> io::Result<Self> {
        let capacity_bytes = capacity_bytes(next_offset, spare_records)?;
        file.set_len(capacity_bytes as u64)?;
        // SAFETY: the file is open read-write and the mapping never outlives
        // this writer. As with any shared file mapping, no other process may
        // truncate or rewrite the file while it is mapped.
        let mmap = unsafe { MmapOptions::new().len(capacity_bytes).map_mut(&file)? };
        Ok(Self {
            mmap: Some(mmap),
            file,
            _lock: lock,
            next_offset,
            capacity_bytes,
        })
    }

    #[inline]
    fn mapping(&mut self) -> &mut MmapMut {
        self.mmap
            .as_mut()
            .expect("WAL mapping is present until the writer is finalized")
    }

    /// Appends `record` at the next byte offset in the log.
    ///
    /// Usually this copies into already-mapped memory. If the record would
    /// exceed the current mapping, the file is grown and remapped first.
    pub fn append(&mut self, record: WalRecord) -> io::Result<()> {
        if self.next_offset + WAL_RECORD_SIZE > self.capacity_bytes {
            self.grow()?;
        }
        let start = self.next_offset;
        self.mapping()[start..start + WAL_RECORD_SIZE].copy_from_slice(&record.encode());
        self.next_offset += WAL_RECORD_SIZE;
        Ok(())
    }

    fn grow(&mut self) -> io::Result<()> {
        let new_capacity = grown_capacity(self.capacity_bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "WAL capacity overflows usize")
        })?;
        // Extending a file while it is mapped is allowed on every supported
        // platform; only shrinking requires unmapping first.
        self.file.set_len(new_capacity as u64)?;
        // SAFETY: as in `map`.
        let mmap = unsafe { MmapOptions::new().len(new_capacity).map_mut(&self.file)? };
        self.mmap = Some(mmap);
        self.capacity_bytes = new_capacity;
        Ok(())
    }

    /// Writes dirty mapped pages back to the file and waits until the
    /// storage device reports them durable (`msync` / `FlushViewOfFile` +
    /// `FlushFileBuffers`).
    ///
    /// If this returns an error, treat the log as damaged rather than
    /// retrying and carrying on: the OS may already have discarded the pages
    /// it failed to write, so a later successful flush does not prove they
    /// reached the disk. See the [module docs](self#durability-and-its-limits).
    pub fn flush(&self) -> io::Result<()> {
        match &self.mmap {
            Some(mmap) => mmap.flush(),
            None => Ok(()),
        }
    }

    /// Flushes the log, releases the mapping, trims the preallocated tail,
    /// and syncs the file, leaving exactly the header plus every record.
    ///
    /// Consumes the writer so nothing can be appended afterwards; use
    /// [`open_append`](Self::open_append) to continue the log later. Dropping
    /// a writer performs the same steps but ignores any I/O error.
    pub fn finalize(mut self) -> io::Result<()> {
        self.release()
    }

    fn release(&mut self) -> io::Result<()> {
        let Some(mmap) = self.mmap.take() else {
            return Ok(());
        };
        mmap.flush()?;
        // Windows refuses to shrink a file while any view of it is mapped.
        drop(mmap);
        self.file.set_len(self.next_offset as u64)?;
        self.file.sync_all()
    }

    /// Returns the number of records in the log, including any that were
    /// already present when it was opened with [`open_append`](Self::open_append).
    #[inline(always)]
    pub fn len(&self) -> usize {
        (self.next_offset - WAL_HEADER_SIZE) / WAL_RECORD_SIZE
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.next_offset == WAL_HEADER_SIZE
    }
}

impl Drop for WalWriter {
    fn drop(&mut self) {
        // Best-effort finalization: callers can call `finalize` themselves
        // when they need to observe and handle any I/O error.
        let _ = self.release();
    }
}

/// Everything a WAL file holds: see [`read`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalContents {
    /// The capacity of the engine the log was written for, or `None` if
    /// an older version wrote it and nothing has recorded it since.
    pub engine_capacity: Option<usize>,
    /// The tick count of the engine the log was written for (4096 for a
    /// log that predates the field).
    pub tick_count: usize,
    /// Every valid record, in log order.
    pub records: Vec<WalRecord>,
}

/// Reads a WAL file for replay: the engine capacity and tick count from its
/// header, and every valid record.
///
/// Reading stops at the first partial or invalid record, which marks the end
/// of the log (for example the zero-filled preallocated tail left by a crash,
/// or a torn final write). A missing or unsupported header is reported as
/// [`io::ErrorKind::InvalidData`].
///
/// The file is read into memory with plain I/O rather than mapped. A copy
/// cannot race a writer that is appending to the same file: at worst it ends
/// in a half-written record, which fails its checksum and ends the log.
pub fn read<P: AsRef<Path>>(path: P) -> io::Result<WalContents> {
    let (header, bytes) = load(path.as_ref())?;
    Ok(WalContents {
        engine_capacity: header.engine_capacity,
        tick_count: header.tick_count,
        records: valid_records(&bytes[WAL_HEADER_SIZE..]).collect(),
    })
}

/// Reads a whole log and checks its header. The records stay encoded, so
/// a replay can decode them one at a time instead of holding the log in
/// memory twice.
fn load(path: &Path) -> io::Result<(Header, Vec<u8>)> {
    let bytes = std::fs::read(path)?;
    let header = validate_header(&bytes)?;
    Ok((header, bytes))
}

/// Checks that `records` can bring a checkpoint taken just before
/// `first_sequence` exactly to the end of the log: their sequence numbers
/// count up by one, the first is not after `first_sequence`, and the last
/// is not before `first_sequence - 1`. An empty log passes: it holds
/// nothing to check, as a log started right at a checkpoint.
fn check_continuity(
    records: impl Iterator<Item = WalRecord>,
    first_sequence: u64,
) -> io::Result<()> {
    let mut previous: Option<u64> = None;
    for record in records {
        let sequence = record.sequence;
        match previous {
            None if sequence > first_sequence => {
                return Err(invalid_data(format!(
                    "the log starts at sequence {sequence}, after the checkpoint's \
                     next sequence {first_sequence}: the requests in between are missing"
                )));
            }
            Some(previous) if previous.checked_add(1) != Some(sequence) => {
                return Err(invalid_data(format!(
                    "sequence {sequence} follows {previous} in the log: \
                     sequence numbers must count up by one"
                )));
            }
            _ => {}
        }
        previous = Some(sequence);
    }
    let ends_before_checkpoint = |last: u64| {
        last.checked_add(1)
            .is_some_and(|next| next < first_sequence)
    };
    match previous {
        Some(last) if ends_before_checkpoint(last) => Err(invalid_data(format!(
            "the log ends at sequence {last}, but the checkpoint's next sequence is \
                 {first_sequence}: the log lost requests the checkpoint includes \
                 (flush the log before writing a checkpoint)"
        ))),
        _ => Ok(()),
    }
}

/// Rebuilds an engine from a WAL file alone: creates an
/// [`Engine`] with the capacity and tick count the log records, and applies
/// every record
/// to it with [`WalRecord::apply_to`], sending the events to `sink`.
///
/// Because the engine is deterministic, the result is the book the live
/// engine had after its last logged request, and `sink` receives the same
/// events it emitted (see chapter 9 on what to do with them).
///
/// Fails with [`io::ErrorKind::InvalidData`] if the log does not record its
/// capacity (an older log that nothing has continued yet); [`read`] it and
/// replay into an engine you build instead. Allocates (it reads the file
/// into memory), so it belongs in recovery, not on the hot path.
///
/// The sequence numbers are not checked: a log replayed from its start
/// needs none of them. [`replay_from`] does check them.
///
/// This reads the log without locking it, which suits a replica or an
/// audit. To restart and continue the log, use [`WalWriter::recover`]: a
/// writer opened after this call may find records this call never saw.
pub fn replay<P, S>(path: P, sink: &mut S) -> io::Result<Engine>
where
    P: AsRef<Path>,
    S: EventSink + ?Sized,
{
    let (header, bytes) = load(path.as_ref())?;
    let mut engine = header.new_engine()?;
    for record in valid_records(&bytes[WAL_HEADER_SIZE..]) {
        record.apply_to(&mut engine, sink);
    }
    Ok(engine)
}

/// Brings an engine restored from a checkpoint up to date: applies to
/// `engine` every record of the log whose sequence number is
/// `first_sequence` or more, with [`WalRecord::apply_to`], and returns how
/// many it applied.
///
/// Pass the checkpoint's [`next_sequence`](crate::Checkpoint::next_sequence):
/// the records before it are already in the snapshot. That relies on the
/// sequence numbers counting up by one with every record, as they do when
/// requests are numbered 0, 1, 2, ... (chapter 9), so this checks it.
///
/// Before applying anything, it fails:
///
/// - with [`io::ErrorKind::InvalidInput`] if the log records a capacity or
///   tick count other than the engine's;
/// - with [`io::ErrorKind::InvalidData`] if the log cannot continue the
///   checkpoint exactly: two records whose sequence numbers do not count up
///   by one (a gap, a repeat, a renumbered restart), a log that starts after
///   `first_sequence` (requests are missing), or a log that ends before
///   `first_sequence - 1`. The last one means the checkpoint is ahead of
///   the log: the log lost requests the checkpoint already includes, as
///   after a power loss when the log was not flushed before the checkpoint
///   was written. Carrying on would continue the log with a hole in it.
///
/// An empty log is accepted, and applies nothing: it is what a log started
/// right at a checkpoint holds.
///
/// Like [`replay`], this does not lock the log; to restart and continue it,
/// use [`WalWriter::recover_from`].
pub fn replay_from<P, S>(
    path: P,
    engine: &mut Engine,
    first_sequence: u64,
    sink: &mut S,
) -> io::Result<usize>
where
    P: AsRef<Path>,
    S: EventSink + ?Sized,
{
    let (header, bytes) = load(path.as_ref())?;
    header.check_engine(engine)?;
    let records = || valid_records(&bytes[WAL_HEADER_SIZE..]);
    check_continuity(records(), first_sequence)?;
    let mut applied = 0;
    for record in records().filter(|record| record.sequence >= first_sequence) {
        record.apply_to(engine, sink);
        applied += 1;
    }
    Ok(applied)
}

/// Reads every valid record from a WAL file, like [`read`] without the
/// header's engine capacity.
pub fn read_all<P: AsRef<Path>>(path: P) -> io::Result<Vec<WalRecord>> {
    read(path).map(|contents| contents.records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;
    use std::path::PathBuf;

    /// A per-process temp file path that is removed when dropped.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("wal_{name}_{}.bin", std::process::id()));
            // A file left behind by an aborted earlier run would make
            // `WalWriter::create` fail, so start from a clean slate.
            let _ = std::fs::remove_file(&path);
            Self(path)
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(lock_path(&self.0));
        }
    }

    const ORDER_TYPES: [OrderType; 4] = [
        OrderType::Limit,
        OrderType::ImmediateOrCancel,
        OrderType::Market,
        OrderType::PostOnly,
    ];

    const SELF_TRADE_MODES: [SelfTradePrevention; 4] = [
        SelfTradePrevention::Allow,
        SelfTradePrevention::CancelResting,
        SelfTradePrevention::CancelIncoming,
        SelfTradePrevention::CancelBoth,
    ];

    /// Every kind of record, every order type and self-trade mode, and
    /// accounts both zero and not, over `sample(0..30)`.
    fn sample(i: u64) -> WalRecord {
        let variant = (i / 3 % 4) as usize;
        match i % 3 {
            2 => match i % 5 {
                0 => WalRecord::reduce(i - 1, i % 7 + 1, i),
                1 => WalRecord::cancel(i - 1, i),
                2 => WalRecord::cancel_account(i as u32 * 7, i),
                3 => WalRecord::cancel_all(i),
                _ => WalRecord::set_risk_limits(
                    RiskLimits {
                        max_order_qty: i * 1_000,
                        price_band: i.is_multiple_of(2).then_some(i as u32),
                    },
                    i,
                ),
            },
            0 => WalRecord::new_order(i, Side::Buy, 100 + i as u32, 10 + i, i),
            _ => WalRecord::submit(
                NewOrder::limit(i, Side::Sell, 200 + i as u32, u64::MAX - i)
                    .with_type(ORDER_TYPES[variant])
                    .with_account(i as u32 * 1_000_003)
                    .with_self_trade_prevention(SELF_TRADE_MODES[variant]),
                i,
            ),
        }
    }

    /// The engine capacity the test logs are written for.
    const TEST_CAPACITY: usize = 64;

    /// An engine like the one the test logs are written for.
    fn test_engine() -> Engine {
        Engine::new(TEST_CAPACITY)
    }

    /// Builds a raw log image: a valid header followed by the given slots.
    fn image(slots: &[[u8; WAL_RECORD_SIZE]]) -> Vec<u8> {
        let mut bytes = encode_header(TEST_CAPACITY, DEFAULT_TICKS).to_vec();
        for slot in slots {
            bytes.extend_from_slice(slot);
        }
        bytes
    }

    /// The old layout used two u64 dimensions and had no header checksum.
    fn legacy_header(version: u32, capacity: u64, ticks: u64) -> [u8; WAL_HEADER_SIZE] {
        let mut bytes = [0; WAL_HEADER_SIZE];
        bytes[..8].copy_from_slice(&WAL_MAGIC);
        bytes[8..12].copy_from_slice(&version.to_le_bytes());
        bytes[12..16].copy_from_slice(&(WAL_RECORD_SIZE as u32).to_le_bytes());
        bytes[16..24].copy_from_slice(&capacity.to_le_bytes());
        bytes[24..32].copy_from_slice(&ticks.to_le_bytes());
        bytes
    }

    #[test]
    fn header_rejects_every_flipped_bit_and_truncation() {
        let good = encode_header(3, DEFAULT_TICKS);
        let header = validate_header(&good).unwrap();
        assert_eq!(header.engine_capacity, Some(3));
        assert_eq!(header.tick_count, DEFAULT_TICKS);
        for byte in 0..good.len() {
            for bit in 0..8 {
                let mut bad = good;
                bad[byte] ^= 1 << bit;
                assert!(
                    matches!(validate_header(&bad), Err(err) if err.kind() == io::ErrorKind::InvalidData),
                    "byte {byte}, bit {bit}"
                );
            }
        }
        for len in 0..good.len() {
            assert!(validate_header(&good[..len]).is_err(), "length {len}");
        }
    }

    #[test]
    fn header_rejects_impossible_engine_dimensions() {
        for (capacity, ticks) in [
            (0, DEFAULT_TICKS),
            (u32::MAX as usize, DEFAULT_TICKS),
            (3, 0),
            (3, MAX_LADDER_TICKS + 1),
        ] {
            // Even a correctly checksummed header must describe a possible engine.
            assert!(validate_header(&encode_header(capacity, ticks)).is_err());
        }
        assert!(validate_header(&legacy_header(5, u64::MAX, DEFAULT_TICKS as u64)).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn corrupted_header_is_refused_before_replay_or_append() {
        let path = TempPath::new("corrupt_header");
        let engine = Engine::new(3);
        let records = [
            WalRecord::new_order(1, Side::Buy, 100, 1, 0).encode(),
            WalRecord::new_order(2, Side::Buy, 100, 1, 1).encode(),
        ];
        let mut good = encode_header(engine.capacity(), engine.tick_count()).to_vec();
        for record in records {
            good.extend_from_slice(&record);
        }
        for byte in [16, 20] {
            let mut bad = good.clone();
            bad[byte] ^= 2; // Capacity 3 -> 1, or a different valid tick count.
            std::fs::write(&path.0, &bad).unwrap();
            assert!(matches!(read(&path.0), Err(err) if err.kind() == io::ErrorKind::InvalidData));
            let mut events = Vec::new();
            assert!(
                matches!(replay(&path.0, &mut events), Err(err) if err.kind() == io::ErrorKind::InvalidData)
            );
            let mut restored = Engine::new(3);
            let before = restored.snapshot();
            assert!(
                matches!(replay_from(&path.0, &mut restored, 0, &mut events), Err(err) if err.kind() == io::ErrorKind::InvalidData)
            );
            assert!(
                events.is_empty(),
                "replay emitted events before rejecting the header"
            );
            assert_eq!(restored.snapshot(), before);
            assert!(
                matches!(WalWriter::open_append(&path.0, &engine, 4), Err(err) if err.kind() == io::ErrorKind::InvalidData)
            );
            assert_eq!(
                std::fs::read(&path.0).unwrap(),
                bad,
                "append modified the log"
            );
        }
    }

    fn file_len(path: &TempPath) -> usize {
        std::fs::metadata(&path.0).unwrap().len() as usize
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn create_refuses_to_overwrite_an_existing_log() {
        let path = TempPath::new("no_overwrite");
        let original = image(&[sample(0).encode()]);
        std::fs::write(&path.0, &original).unwrap();

        let err = WalWriter::create(&path.0, &test_engine(), 4)
            .err()
            .expect("create must not open an existing file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&path.0).unwrap(),
            original,
            "log was modified"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_failed_create_leaves_no_file_behind() {
        let path = TempPath::new("failed_create");

        let err = WalWriter::create(&path.0, &test_engine(), usize::MAX)
            .err()
            .expect("a capacity that overflows must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!path.0.exists(), "the failed create left a file behind");

        // So the next attempt, with a capacity that fits, succeeds.
        WalWriter::create(&path.0, &test_engine(), 4)
            .unwrap()
            .finalize()
            .unwrap();
    }

    #[test]
    fn encode_decode_roundtrip() {
        for i in 0..30 {
            let record = sample(i);
            assert_eq!(WalRecord::decode(&record.encode()), Ok(record));
        }
    }

    #[test]
    fn decode_rejects_zeroed_and_corrupted_records() {
        assert_eq!(
            WalRecord::decode(&[0; WAL_RECORD_SIZE]),
            Err(WalDecodeError::InvalidKind(0))
        );

        let good = sample(0).encode();
        let mut bad_side = good;
        bad_side[1] = 7;
        assert_eq!(
            WalRecord::decode(&bad_side),
            Err(WalDecodeError::InvalidSide(7))
        );
        let mut bad_type = good;
        bad_type[2] = 4;
        assert_eq!(
            WalRecord::decode(&bad_type),
            Err(WalDecodeError::InvalidOrderType(4))
        );

        let mut bad_mode = good;
        bad_mode[3] = 4;
        assert_eq!(
            WalRecord::decode(&bad_mode),
            Err(WalDecodeError::InvalidSelfTradePrevention(4))
        );

        // Every single-bit flip anywhere in the record, the account and the
        // checksum included, is detected, whether the account was zero
        // (sample 0) or not (sample 1). A flip in bytes 0 to 3 may be caught
        // as an invalid kind, side, order type or mode instead.
        for record in [good, sample(1).encode()] {
            for byte in 0..WAL_RECORD_SIZE {
                for bit in 0..8 {
                    let mut torn = record;
                    torn[byte] ^= 1 << bit;
                    assert!(
                        WalRecord::decode(&torn).is_err(),
                        "flip of bit {bit} in byte {byte} went undetected"
                    );
                }
            }
        }
    }

    #[test]
    fn a_record_for_account_zero_keeps_its_version_2_bytes() {
        // The bytes chapter 9 shows for this record, written by version 2.
        let version_2 = [
            0x01, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00, // kind, side, type, -, tick
            0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // order id
            0x0e, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // quantity
            0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // sequence
            0x16, 0x08, 0x01, 0x21, 0x00, 0x00, 0x00, 0x00, // checksum, account
        ];
        let record = WalRecord::new_order(6, Side::Buy, 102, 14, 5);
        assert_eq!(record.encode(), version_2);
        assert_eq!(WalRecord::decode(&version_2), Ok(record));
    }

    #[test]
    fn growth_doubles_a_small_log_and_is_bounded_for_a_large_one() {
        assert_eq!(grown_capacity(192), Some(384));
        assert_eq!(grown_capacity(MAX_GROWTH_BYTES), Some(2 * MAX_GROWTH_BYTES));
        assert_eq!(
            grown_capacity(MAX_GROWTH_BYTES + 72),
            Some(2 * MAX_GROWTH_BYTES + 72),
            "a log above the limit grows by the limit, not by its own size"
        );
        assert_eq!(grown_capacity(usize::MAX - 8), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_live_log_can_be_read_while_its_writer_appends() {
        let path = TempPath::new("live_read");
        let mut writer = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        writer.append(sample(0)).unwrap();
        writer.append(sample(1)).unwrap();
        // Not finalized: the file is still mapped, locked and preallocated.
        assert_eq!(read_all(&path.0).unwrap(), [sample(0), sample(1)]);

        writer.append(sample(3)).unwrap();
        let replica = replay(&path.0, &mut |_: Event| {}).unwrap();
        assert_eq!(replica.capacity(), TEST_CAPACITY);
        assert_eq!(read_all(&path.0).unwrap().len(), 3);
        writer.finalize().unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn append_grow_finalize_and_read_back() {
        let path = TempPath::new("roundtrip");
        let mut writer = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        // Force several growths beyond the preallocated capacity.
        for i in 0..10 {
            writer.append(sample(i)).unwrap();
        }
        assert_eq!(writer.len(), 10);
        writer.finalize().unwrap();

        assert_eq!(file_len(&path), WAL_HEADER_SIZE + 10 * WAL_RECORD_SIZE);
        let records = read_all(&path.0).unwrap();
        assert_eq!(records, (0..10).map(sample).collect::<Vec<_>>());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn dropping_a_writer_finalizes_it() {
        let path = TempPath::new("drop");
        {
            let mut writer = WalWriter::create(&path.0, &test_engine(), 8).unwrap();
            writer.append(sample(0)).unwrap();
        }
        assert_eq!(file_len(&path), WAL_HEADER_SIZE + WAL_RECORD_SIZE);
        assert_eq!(read_all(&path.0).unwrap(), vec![sample(0)]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn finalizing_an_empty_log_keeps_only_the_header() {
        // The preallocated space is trimmed, but the header stays: an empty
        // log is still a valid log that `open_append` can continue.
        let path = TempPath::new("empty");
        let writer = WalWriter::create(&path.0, &test_engine(), 16).unwrap();
        assert!(writer.is_empty());
        writer.finalize().unwrap();

        assert_eq!(file_len(&path), WAL_HEADER_SIZE);
        assert!(read_all(&path.0).unwrap().is_empty());
        let writer = WalWriter::open_append(&path.0, &test_engine(), 1).unwrap();
        assert!(writer.is_empty());
    }

    // Crash images are written directly: a writer leaked with
    // `mem::forget` would keep its view mapped, which blocks the truncation
    // `open_append` performs on Windows.

    #[test]
    #[cfg_attr(miri, ignore)]
    fn read_stops_at_zeroed_preallocated_tail() {
        let path = TempPath::new("zero_tail");
        let mut slots: Vec<_> = (0..3).map(|i| sample(i).encode()).collect();
        slots.extend([[0u8; WAL_RECORD_SIZE]; 5]);
        std::fs::write(&path.0, image(&slots)).unwrap();

        assert_eq!(
            read_all(&path.0).unwrap(),
            (0..3).map(sample).collect::<Vec<_>>()
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn read_stops_before_a_torn_record() {
        let path = TempPath::new("torn");
        let mut slots: Vec<_> = (0..4).map(|i| sample(i).encode()).collect();
        slots[2][20] ^= 0xFF;
        std::fs::write(&path.0, image(&slots)).unwrap();

        assert_eq!(
            read_all(&path.0).unwrap(),
            (0..2).map(sample).collect::<Vec<_>>()
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn read_ignores_a_partial_trailing_record() {
        let path = TempPath::new("partial");
        let mut bytes = image(&[sample(0).encode(), sample(1).encode()]);
        bytes.extend_from_slice(&sample(2).encode()[..17]);
        std::fs::write(&path.0, bytes).unwrap();

        assert_eq!(read_all(&path.0).unwrap(), vec![sample(0), sample(1)]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn open_append_resumes_after_the_last_valid_record() {
        let path = TempPath::new("resume");
        let mut slots: Vec<_> = (0..3).map(|i| sample(i).encode()).collect();
        slots[2][9] ^= 0x10; // torn third record
        slots.push(sample(3).encode()); // stale data after the tear
        std::fs::write(&path.0, image(&slots)).unwrap();

        let mut writer = WalWriter::open_append(&path.0, &test_engine(), 2).unwrap();
        assert_eq!(writer.len(), 2);
        for i in 10..15 {
            writer.append(sample(i)).unwrap();
        }
        writer.finalize().unwrap();

        let expected: Vec<_> = (0..2).chain(10..15).map(sample).collect();
        assert_eq!(read_all(&path.0).unwrap(), expected);
        assert_eq!(file_len(&path), WAL_HEADER_SIZE + 7 * WAL_RECORD_SIZE);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn open_append_upgrades_older_logs() {
        for old_version in 1..WAL_FORMAT_VERSION {
            // Limit orders and cancels for account 0: the records an older
            // log can hold, with every newer byte zero.
            let path = TempPath::new(&format!("v{old_version}"));
            let old: Vec<_> = vec![
                WalRecord::new_order(1, Side::Buy, 100, 5, 0),
                WalRecord::cancel(1, 1),
            ];
            let capacity = if old_version >= 4 {
                TEST_CAPACITY as u64
            } else {
                0
            };
            let ticks = if old_version >= 5 {
                10_000
            } else {
                DEFAULT_TICKS
            };
            let mut bytes = image(&old.iter().map(WalRecord::encode).collect::<Vec<_>>());
            bytes[..WAL_HEADER_SIZE].copy_from_slice(&legacy_header(
                old_version,
                capacity,
                if old_version >= 5 { ticks as u64 } else { 0 },
            ));
            std::fs::write(&path.0, &bytes).unwrap();
            let contents = read(&path.0).unwrap();
            assert_eq!(
                contents.engine_capacity,
                (capacity != 0).then_some(TEST_CAPACITY)
            );
            assert_eq!(contents.tick_count, ticks);
            assert_eq!(
                read_all(&path.0).unwrap(),
                old,
                "version {old_version} is read"
            );

            let new = WalRecord::submit(NewOrder::market(2, Side::Sell, 3).with_account(9), 2);
            let engine = Engine::with_ticks(TEST_CAPACITY, ticks);
            let mut writer = WalWriter::open_append(&path.0, &engine, 4).unwrap();
            assert_eq!(writer.len(), old.len());
            writer.append(new).unwrap();
            writer.finalize().unwrap();

            let bytes = std::fs::read(&path.0).unwrap();
            assert_eq!(read_u32(&bytes, 8), WAL_FORMAT_VERSION);
            assert_eq!(
                read(&path.0).unwrap(),
                WalContents {
                    engine_capacity: Some(TEST_CAPACITY),
                    tick_count: ticks,
                    records: vec![old[0], old[1], new],
                }
            );
            assert_eq!(file_len(&path), WAL_HEADER_SIZE + 3 * WAL_RECORD_SIZE);
            // The upgraded file must remain writable and retain its prefix.
            let mut writer = WalWriter::open_append(&path.0, &engine, 1).unwrap();
            writer.append(WalRecord::cancel(2, 3)).unwrap();
            writer.finalize().unwrap();
            assert_eq!(
                read_all(&path.0).unwrap(),
                [old[0], old[1], new, WalRecord::cancel(2, 3)]
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn replay_rebuilds_the_book_with_the_recorded_capacity() {
        let path = TempPath::new("replay");
        let requests = [
            WalRecord::new_order(1, Side::Sell, 100, 5, 0),
            WalRecord::new_order(2, Side::Buy, 99, 4, 1),
            WalRecord::new_order(3, Side::Buy, 100, 2, 2),
            WalRecord::reduce(2, 1, 3),
        ];
        let mut live = Engine::with_ticks(TEST_CAPACITY, 10_000);
        let mut live_events = Vec::new();
        let mut writer = WalWriter::create(&path.0, &live, 4).unwrap();
        for record in requests {
            writer.append(record).unwrap();
            record.apply_to(&mut live, &mut live_events);
        }
        writer.finalize().unwrap();

        let mut replayed_events: Vec<Event> = Vec::new();
        let replica = replay(&path.0, &mut replayed_events).unwrap();
        assert_eq!(replica.capacity(), TEST_CAPACITY);
        assert_eq!(replica.tick_count(), 10_000);
        assert_eq!(replayed_events, live_events);
        assert_eq!(replica.depth_snapshot(Side::Sell, 9), [(100, 3)]);
        assert_eq!(replica.depth_snapshot(Side::Buy, 9), [(99, 3)]);

        // A log that does not know its capacity cannot be replayed blindly.
        let mut bytes = std::fs::read(&path.0).unwrap();
        bytes[..WAL_HEADER_SIZE].copy_from_slice(&legacy_header(5, 0, 10_000));
        std::fs::write(&path.0, bytes).unwrap();
        let err = replay(&path.0, &mut |_: Event| {})
            .err()
            .expect("an unknown capacity must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_second_writer_is_refused_while_the_first_is_live() {
        let path = TempPath::new("lock");
        let mut first = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        first.append(sample(0)).unwrap();

        for second in [
            WalWriter::open_append(&path.0, &test_engine(), 4),
            WalWriter::create(&path.0, &test_engine(), 4),
        ] {
            let err = second.err().expect("a second writer must be refused");
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        }

        // The refused writers did not touch the log: the first carries on.
        first.append(sample(1)).unwrap();
        first.finalize().unwrap();
        assert_eq!(read_all(&path.0).unwrap(), [sample(0), sample(1)]);

        // With the first writer gone, the lock is free again.
        let mut next = WalWriter::open_append(&path.0, &test_engine(), 4).unwrap();
        next.append(sample(2)).unwrap();
        next.finalize().unwrap();
        assert_eq!(read_all(&path.0).unwrap().len(), 3);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn replay_from_finishes_what_a_snapshot_started() {
        let path = TempPath::new("replay_from");
        let mut live = Engine::new(TEST_CAPACITY);
        let mut writer = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        let mut snapshot = None;
        for sequence in 0..8u64 {
            let side = if sequence % 2 == 0 {
                Side::Buy
            } else {
                Side::Sell
            };
            let record = WalRecord::new_order(sequence + 1, side, 100, 1 + sequence, sequence);
            writer.append(record).unwrap();
            record.apply_to(&mut live, &mut |_: Event| {});
            if sequence == 4 {
                snapshot = Some(live.snapshot());
            }
        }
        writer.finalize().unwrap();

        let mut restored = Engine::restore(&snapshot.unwrap()).unwrap();
        let applied = replay_from(&path.0, &mut restored, 5, &mut |_: Event| {}).unwrap();
        assert_eq!(applied, 3);
        assert_eq!(restored.snapshot(), live.snapshot());

        let mut wrong_size = Engine::with_ticks(TEST_CAPACITY, 8_192);
        let err = replay_from(&path.0, &mut wrong_size, 0, &mut |_: Event| {})
            .expect_err("another capacity must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(wrong_size.live_order_count(), 0, "nothing was applied");
    }

    /// Resting buy orders with sequence numbers `0..count`.
    fn resting_buys(count: u64) -> Vec<WalRecord> {
        (0..count)
            .map(|sequence| WalRecord::new_order(sequence + 1, Side::Buy, 100, 1, sequence))
            .collect()
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn recover_replays_and_continues_one_reading_of_the_log() {
        let path = TempPath::new("recover");
        let records = resting_buys(4);
        // A crash image: three whole records, a torn fourth, zeroed room.
        let mut torn = records[3].encode();
        torn[WAL_RECORD_SIZE - 1] ^= 0xFF;
        let crashed = image(&[
            records[0].encode(),
            records[1].encode(),
            records[2].encode(),
            torn,
            [0; WAL_RECORD_SIZE],
        ]);
        std::fs::write(&path.0, crashed).unwrap();

        let mut events: Vec<Event> = Vec::new();
        let (mut engine, mut writer) = WalWriter::recover(&path.0, 4, &mut events).unwrap();
        assert_eq!(engine.capacity(), TEST_CAPACITY);
        assert_eq!(engine.live_order_count(), 3);
        assert_eq!(
            writer.len(),
            3,
            "the writer continues after what was applied"
        );
        assert_eq!(events.len(), 3);

        // The log carries on from there, and replays to the same book.
        writer.append(records[3]).unwrap();
        records[3].apply_to(&mut engine, &mut events);
        writer.finalize().unwrap();
        assert_eq!(read_all(&path.0).unwrap(), records);
        let replica = replay(&path.0, &mut |_: Event| {}).unwrap();
        assert_eq!(replica.snapshot(), engine.snapshot());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn recover_is_refused_while_another_writer_is_live() {
        let path = TempPath::new("recover_lock");
        let mut live = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        live.append(sample(0)).unwrap();

        let mut events: Vec<Event> = Vec::new();
        let err = WalWriter::recover(&path.0, 4, &mut events)
            .err()
            .expect("a log that can still change must not be recovered");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let mut engine = test_engine();
        let err = WalWriter::recover_from(&path.0, &mut engine, 0, 4, &mut events)
            .err()
            .expect("a log that can still change must not be recovered");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(events.is_empty(), "nothing was applied");

        // The live writer is undisturbed.
        live.append(sample(1)).unwrap();
        live.finalize().unwrap();
        assert_eq!(read_all(&path.0).unwrap(), [sample(0), sample(1)]);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn recover_from_continues_a_checkpoint_and_the_log() {
        let path = TempPath::new("recover_from");
        let records = resting_buys(8);
        let mut live = test_engine();
        let mut writer = WalWriter::create(&path.0, &live, 4).unwrap();
        let mut snapshot = None;
        for record in &records {
            writer.append(*record).unwrap();
            record.apply_to(&mut live, &mut |_: Event| {});
            if record.sequence == 4 {
                snapshot = Some(live.snapshot());
            }
        }
        writer.finalize().unwrap();
        let snapshot = snapshot.unwrap();
        let before = std::fs::read(&path.0).unwrap();

        // A checkpoint the log cannot continue is refused before anything
        // changes: the engine, and the file.
        let mut ahead = Engine::restore(&snapshot).unwrap();
        let err = WalWriter::recover_from(&path.0, &mut ahead, 20, 4, &mut |_: Event| {})
            .err()
            .expect("a checkpoint ahead of the log must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(ahead.snapshot(), snapshot, "nothing was applied");
        assert_eq!(std::fs::read(&path.0).unwrap(), before, "log was modified");

        let mut restored = Engine::restore(&snapshot).unwrap();
        let (applied, writer) =
            WalWriter::recover_from(&path.0, &mut restored, 5, 4, &mut |_: Event| {}).unwrap();
        assert_eq!(applied, 3);
        assert_eq!(writer.len(), 8);
        assert_eq!(restored.snapshot(), live.snapshot());
    }

    /// Writes a log of resting buy orders numbered by `sequences`, replays
    /// it from `first_sequence` into an empty engine, and returns the
    /// result, the events and how many orders rest afterwards.
    fn replay_sequences(
        name: &str,
        sequences: &[u64],
        first_sequence: u64,
    ) -> (io::Result<usize>, Vec<Event>, usize) {
        let path = TempPath::new(&format!("continuity_{name}"));
        let slots: Vec<_> = sequences
            .iter()
            .enumerate()
            .map(|(i, &sequence)| {
                WalRecord::new_order(i as u64 + 1, Side::Buy, 100, 1, sequence).encode()
            })
            .collect();
        std::fs::write(&path.0, image(&slots)).unwrap();
        let mut engine = test_engine();
        let mut events = Vec::new();
        let result = replay_from(&path.0, &mut engine, first_sequence, &mut events);
        (result, events, engine.live_order_count())
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn replay_from_refuses_a_log_that_cannot_continue_the_checkpoint() {
        for (name, sequences, first_sequence) in [
            // The checkpoint is ahead of the log: the log lost 3 and 4.
            ("ahead", &[0, 1, 2][..], 5),
            ("gap", &[0, 1, 3][..], 2),
            ("repeat", &[0, 1, 1, 2][..], 2),
            ("renumbered", &[0, 1, 2, 0, 1][..], 3),
            // Requests 2 and 3 are missing.
            ("late_start", &[4, 5, 6][..], 2),
        ] {
            let (result, events, resting) = replay_sequences(name, sequences, first_sequence);
            let err = result.expect_err(name);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{name}");
            assert!(events.is_empty(), "{name}: events before the refusal");
            assert_eq!(resting, 0, "{name}: the book changed before the refusal");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn replay_from_accepts_a_log_that_continues_the_checkpoint_exactly() {
        for (name, sequences, first_sequence, applied) in [
            // A log started right at a checkpoint holds nothing yet.
            ("empty", &[][..], 7, 0),
            // Nothing was logged after the checkpoint.
            ("caught_up", &[0, 1, 2][..], 3, 0),
            ("from_start", &[0, 1, 2][..], 0, 3),
            ("middle", &[0, 1, 2, 3][..], 2, 2),
            ("starts_at_checkpoint", &[5, 6][..], 5, 2),
        ] {
            let (result, _, resting) = replay_sequences(name, sequences, first_sequence);
            assert_eq!(result.unwrap(), applied, "{name}");
            assert_eq!(resting, applied, "{name}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn open_append_refuses_a_log_written_for_another_capacity() {
        let path = TempPath::new("capacity");
        let mut writer = WalWriter::create(&path.0, &test_engine(), 4).unwrap();
        writer.append(sample(0)).unwrap();
        writer.finalize().unwrap();
        let before = std::fs::read(&path.0).unwrap();

        for other in [
            Engine::new(TEST_CAPACITY + 1),
            Engine::with_ticks(TEST_CAPACITY, 8_192),
        ] {
            let err = WalWriter::open_append(&path.0, &other, 4)
                .err()
                .expect("another engine must be refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(std::fs::read(&path.0).unwrap(), before, "log was modified");
        }

        // The right engine still works.
        assert!(WalWriter::open_append(&path.0, &test_engine(), 4).is_ok());
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn rejects_files_without_a_valid_header() {
        let path = TempPath::new("bad_header");
        let is_invalid_data = |result: io::Result<Vec<WalRecord>>| matches!(result, Err(e) if e.kind() == io::ErrorKind::InvalidData);

        std::fs::write(&path.0, [0u8; 8]).unwrap();
        assert!(is_invalid_data(read_all(&path.0)), "short file");

        let mut bytes = image(&[sample(0).encode()]);
        bytes[0] ^= 0xFF;
        std::fs::write(&path.0, &bytes).unwrap();
        assert!(is_invalid_data(read_all(&path.0)), "bad magic");
        assert!(
            matches!(WalWriter::open_append(&path.0, &test_engine(), 1), Err(e) if e.kind() == io::ErrorKind::InvalidData),
            "open_append must reject a bad magic too"
        );

        let mut bytes = image(&[sample(0).encode()]);
        bytes[8..12].copy_from_slice(&(WAL_FORMAT_VERSION + 1).to_le_bytes());
        std::fs::write(&path.0, &bytes).unwrap();
        assert!(is_invalid_data(read_all(&path.0)), "future version");
    }
}
