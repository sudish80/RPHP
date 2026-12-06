//! rphp-core: the worker pool.
//!
//! `workers` OS threads each own one PHP interpreter (ZTS build): per-thread
//! TSRM blocks, per-thread executor/compiler/SAPI globals. A bounded queue
//! feeds them; when the queue is full the submitter gets an immediate 503
//! signal (backpressure); a per-request timeout yields 504.

pub mod pool;

pub use pool::{Pool, PoolConfig, PoolError};
