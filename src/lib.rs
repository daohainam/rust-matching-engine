//! `matching_engine`: an ultra-low-latency, zero-allocation Central Limit
//! Order Book (CLOB) matching engine.
//!
//! # Architecture
//! - [`pool`]: pre-allocated order arena + intrusive doubly-linked FIFO
//!   queues (index-based, no pointer chasing).
//! - [`bitset`]: hierarchical bitset price ladder (one to four levels,
//!   by the number of ticks) for O(1) best
//!   bid/ask resolution via hardware bit-scan intrinsics.
//! - [`hashmap`]: fixed-capacity, randomly seeded open-addressing flat hash
//!   map from order ID (`u64`) to arena slot (`u32`), for O(1) cancellation.
//! - [`engine`]: the single-threaded matching core tying the above
//!   together (`submit_order`, `reduce_order`, `cancel_order`, and the
//!   mass cancels).
//! - [`events`]: execution report events, the [`EventSink`] trait the
//!   engine streams them through, and a bounded allocation-free
//!   [`EventBatch`] sink.
//! - [`ringbuffer`]: lock-free SPSC ring buffer (Disruptor-style) input
//!   queue with separate producer and consumer handles.
//! - [`wal`]: memory-mapped, checksummed binary write-ahead log for
//!   deterministic replay.
//! - [`snapshot`]: the engine's complete state, and checkpoint files that
//!   let recovery start from a snapshot instead of the first logged request.
//!
//! All data structures used on the hot path (every `Engine` call that
//! changes the book) are pre-allocated up front; the engine performs
//! no heap allocation, `malloc`, or `Box::new` while processing a request.
//! Events are streamed to a caller-supplied [`EventSink`], so a call stays
//! allocation-free as long as the sink does (for example a reused
//! [`EventBatch`] or a `Vec<Event>` with reserved capacity).

pub mod bitset;
pub mod engine;
pub mod events;
pub mod hashmap;
pub mod pool;
pub mod ringbuffer;
pub mod snapshot;
pub mod wal;

pub use engine::{
    Engine, NewOrder, OrderType, RestingOrder, RiskLimits, SelfTradePrevention, DEFAULT_TICKS,
};
pub use events::{CancelRejectReason, Event, EventBatch, EventSink, RejectReason};
pub use pool::Side;
pub use snapshot::{Checkpoint, Snapshot, SnapshotError};

// Compiles and runs every Rust example in README.md as a doctest, so the
// README cannot drift from the API without failing `cargo test`.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;
