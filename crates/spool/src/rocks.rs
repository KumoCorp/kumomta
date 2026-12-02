use self::health::{Health, Policy};
use crate::{
    Spool, SpoolBackpressureTimeout, SpoolCallerDeadlineExceeded, SpoolEntry, SpoolId,
    SpoolUnhealthyError,
};
use anyhow::Context;
use async_trait::async_trait;
use chrono::Utc;
use flume::Sender;
use kumo_chrono_helper::{DateTime, Instant};
use kumo_prometheus::declare_metric;
use rocksdb::perf::get_memory_usage_stats;
use rocksdb::properties::{
    ACTUAL_DELAYED_WRITE_RATE, BACKGROUND_ERRORS, COMPACTION_PENDING,
    ESTIMATE_PENDING_COMPACTION_BYTES, IS_WRITE_STOPPED, NUM_RUNNING_COMPACTIONS,
};
use rocksdb::{
    BottommostLevelCompaction, CompactOptions, DBCompressionType, ErrorKind, IteratorMode,
    LogLevel, Options, WaitForCompactOptions, WriteBatch, WriteOptions, DB,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout_at;

mod health;

#[derive(Serialize, Deserialize, Debug)]
pub struct RocksSpoolParams {
    pub increase_parallelism: Option<i32>,

    pub optimize_level_style_compaction: Option<usize>,
    pub optimize_universal_style_compaction: Option<usize>,
    #[serde(default)]
    pub paranoid_checks: bool,
    #[serde(default)]
    pub compression_type: DBCompressionTypeDef,

    /// If non-zero, we perform bigger reads when doing compaction. If you’re running RocksDB on
    /// spinning disks, you should set this to at least 2MB. That way RocksDB’s compaction is doing
    /// sequential instead of random reads
    pub compaction_readahead_size: Option<usize>,

    #[serde(default)]
    pub level_compaction_dynamic_level_bytes: bool,

    #[serde(default)]
    pub max_open_files: Option<usize>,

    /// Size in bytes of the rocksdb memtable that buffers writes before
    /// being flushed to disk as a new SST file.
    ///
    /// Smaller values produce smaller, more frequent SST files and
    /// trigger compactions sooner -- useful in test setups that need
    /// to force the storage through its full write/compact lifecycle
    /// quickly.  Larger values amortize compaction overhead but
    /// increase memory use and recovery time after restart.  Leave
    /// unset to use the rocksdb default.
    #[serde(default)]
    pub write_buffer_size: Option<usize>,

    /// Number of level-0 SST files at which rocksdb will stop
    /// accepting writes.  Lower values transition the database into
    /// the write-stopped state more quickly when background
    /// compaction cannot keep up, which is useful for tests that
    /// need to deterministically observe that condition.  Leave
    /// unset to use the rocksdb default.
    #[serde(default)]
    pub level0_stop_writes_trigger: Option<i32>,

    #[serde(default)]
    pub log_level: LogLevelDef,

    /// See:
    /// <https://docs.rs/rocksdb/latest/rocksdb/struct.Options.html#method.set_memtable_huge_page_size>
    #[serde(default)]
    pub memtable_huge_page_size: Option<usize>,

    #[serde(
        with = "duration_serde",
        default = "RocksSpoolParams::default_log_file_time_to_roll"
    )]
    pub log_file_time_to_roll: Duration,

    #[serde(
        with = "duration_serde",
        default = "RocksSpoolParams::default_obsolete_files_period"
    )]
    pub obsolete_files_period: Duration,

    #[serde(default)]
    pub limit_concurrent_stores: Option<usize>,
    #[serde(default)]
    pub limit_concurrent_loads: Option<usize>,
    #[serde(default)]
    pub limit_concurrent_removes: Option<usize>,

    /// Upper bound on the wait that `store()` and `remove()` will
    /// tolerate when rocksdb is applying backpressure.  Callers may
    /// provide a shorter deadline (typically derived from an SMTP
    /// client's idle timeout); the effective deadline is the minimum
    /// of the two.  Going longer than the caller-provided value risks
    /// the client timing out and retrying, which would produce
    /// duplicate deliveries -- this option therefore only narrows the
    /// effective deadline, it never extends it.
    #[serde(
        with = "duration_serde",
        default = "RocksSpoolParams::default_store_deadline"
    )]
    pub store_deadline: Duration,

    /// Delay after an error before pausing writes, specified as a duration
    /// string such as `"15s"` or `"2m"`.
    /// Even an isolated error starts this delay. A read, write, or enumeration
    /// returning Corruption or IOError bypasses the delay and immediately
    /// pauses writes until an automatic retry or process restart. Errors in
    /// background flushes and compactions start the delay when the monitor
    /// observes their count increasing.
    #[serde(
        with = "duration_serde",
        default = "RocksSpoolParams::default_error_latch_duration"
    )]
    pub error_latch_duration: Duration,

    /// The duration to pause before an automatic retry, specified as a duration
    /// string such as `"5m"` or `"30s"`. The timer starts when the gate latches
    /// and restarts on each error observation. Must be nonzero when
    /// `allow_error_unlatch` is true. Longer pauses allow more time for
    /// operator inspection.
    #[serde(
        with = "duration_serde",
        default = "RocksSpoolParams::default_error_unlatch_duration"
    )]
    pub error_unlatch_duration: Duration,

    /// Whether writes resume automatically after `error_unlatch_duration`
    /// elapses with the gate latched and error counts unchanged. Defaults to
    /// true. Set to false to keep writes paused until an operator restarts
    /// the process after inspecting the database.
    #[serde(default = "RocksSpoolParams::default_allow_error_unlatch")]
    pub allow_error_unlatch: bool,

    /// Soft maximum total payload size (in bytes) of write operations
    /// coalesced into a single RocksDB `WriteBatch` by the dedicated writer
    /// thread.  A single operation whose payload exceeds this limit is still
    /// accepted as a batch of one.  Must be at least 1.  Defaults to 512 KiB.
    #[serde(default = "RocksSpoolParams::default_write_batch_max_bytes")]
    pub write_batch_max_bytes: usize,

    /// Maximum number of `store()` and `remove()` operations coalesced into
    /// a single RocksDB `WriteBatch` by the dedicated writer thread.  Setting
    /// this to `1` disables coalescing while keeping writes offloaded to the
    /// dedicated writer thread.  Must be at least 1.  Defaults to 64.
    #[serde(default = "RocksSpoolParams::default_write_batch_max_ops")]
    pub write_batch_max_ops: usize,

    /// Maximum number of pending write operations buffered in the bounded
    /// channel feeding the dedicated writer thread.  Must be at least 1.
    /// Defaults to 1024.
    #[serde(default = "RocksSpoolParams::default_write_queue_capacity")]
    pub write_queue_capacity: usize,
}

impl Default for RocksSpoolParams {
    fn default() -> Self {
        Self {
            increase_parallelism: None,
            optimize_level_style_compaction: None,
            optimize_universal_style_compaction: None,
            paranoid_checks: false,
            compression_type: DBCompressionTypeDef::default(),
            compaction_readahead_size: None,
            level_compaction_dynamic_level_bytes: false,
            max_open_files: None,
            write_buffer_size: None,
            level0_stop_writes_trigger: None,
            log_level: LogLevelDef::default(),
            memtable_huge_page_size: None,
            log_file_time_to_roll: Self::default_log_file_time_to_roll(),
            obsolete_files_period: Self::default_obsolete_files_period(),
            limit_concurrent_stores: None,
            limit_concurrent_loads: None,
            limit_concurrent_removes: None,
            store_deadline: Self::default_store_deadline(),
            error_latch_duration: Self::default_error_latch_duration(),
            error_unlatch_duration: Self::default_error_unlatch_duration(),
            allow_error_unlatch: Self::default_allow_error_unlatch(),
            write_batch_max_bytes: Self::default_write_batch_max_bytes(),
            write_batch_max_ops: Self::default_write_batch_max_ops(),
            write_queue_capacity: Self::default_write_queue_capacity(),
        }
    }
}

impl RocksSpoolParams {
    fn default_log_file_time_to_roll() -> Duration {
        Duration::from_secs(86400)
    }

    fn default_obsolete_files_period() -> Duration {
        Duration::from_secs(6 * 60 * 60)
    }

    fn default_store_deadline() -> Duration {
        Duration::from_secs(30)
    }

    fn default_error_latch_duration() -> Duration {
        Duration::from_secs(15)
    }

    fn default_error_unlatch_duration() -> Duration {
        Duration::from_secs(5 * 60)
    }

    fn default_allow_error_unlatch() -> bool {
        true
    }

    fn default_write_batch_max_bytes() -> usize {
        512 * 1024
    }

    fn default_write_batch_max_ops() -> usize {
        64
    }

    fn default_write_queue_capacity() -> usize {
        1024
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.write_batch_max_bytes >= 1,
            "write_batch_max_bytes must be at least 1"
        );
        anyhow::ensure!(
            self.write_batch_max_ops >= 1,
            "write_batch_max_ops must be at least 1"
        );
        anyhow::ensure!(
            self.write_queue_capacity >= 1,
            "write_queue_capacity must be at least 1"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub enum DBCompressionTypeDef {
    None,
    Snappy,
    Zlib,
    Bz2,
    Lz4,
    Lz4hc,
    Zstd,
}

impl From<DBCompressionTypeDef> for DBCompressionType {
    fn from(val: DBCompressionTypeDef) -> Self {
        match val {
            DBCompressionTypeDef::None => DBCompressionType::None,
            DBCompressionTypeDef::Snappy => DBCompressionType::Snappy,
            DBCompressionTypeDef::Zlib => DBCompressionType::Zlib,
            DBCompressionTypeDef::Bz2 => DBCompressionType::Bz2,
            DBCompressionTypeDef::Lz4 => DBCompressionType::Lz4,
            DBCompressionTypeDef::Lz4hc => DBCompressionType::Lz4hc,
            DBCompressionTypeDef::Zstd => DBCompressionType::Zstd,
        }
    }
}

impl Default for DBCompressionTypeDef {
    fn default() -> Self {
        Self::Snappy
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub enum LogLevelDef {
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
    Header,
}

impl Default for LogLevelDef {
    fn default() -> Self {
        Self::Info
    }
}

impl From<LogLevelDef> for LogLevel {
    fn from(val: LogLevelDef) -> Self {
        match val {
            LogLevelDef::Debug => LogLevel::Debug,
            LogLevelDef::Info => LogLevel::Info,
            LogLevelDef::Warn => LogLevel::Warn,
            LogLevelDef::Error => LogLevel::Error,
            LogLevelDef::Fatal => LogLevel::Fatal,
            LogLevelDef::Header => LogLevel::Header,
        }
    }
}

pub struct RocksSpool {
    db: Arc<DB>,
    runtime: Handle,
    limit_concurrent_stores: Option<Arc<Semaphore>>,
    limit_concurrent_loads: Option<Arc<Semaphore>>,
    limit_concurrent_removes: Option<Arc<Semaphore>>,
    /// Error observations and the gate shared by foreground operations
    /// and the monitor.
    health: Arc<Health>,
    store_deadline: Duration,
    writer: RocksWriter,
}

impl Drop for RocksSpool {
    fn drop(&mut self) {
        stop_writer_blocking(&self.writer.shutting_down, &self.writer.lifecycle);
    }
}

enum WriteKind {
    Put { id: SpoolId, data: Arc<Box<[u8]>> },
    Delete { id: SpoolId },
}

impl WriteKind {
    /// Approximate WAL payload size used to budget coalesced batches.
    /// `Delete` only carries the 16-byte key so removals piggyback cheaply
    /// onto store batches.
    fn payload_bytes(&self) -> usize {
        match self {
            Self::Put { id, data } => id.as_bytes().len().saturating_add(data.len()),
            Self::Delete { id } => id.as_bytes().len(),
        }
    }

    fn apply(&self, batch: &mut WriteBatch) {
        match self {
            Self::Put { id, data } => batch.put(id.as_bytes(), &**data),
            Self::Delete { id } => batch.delete(id.as_bytes()),
        }
    }
}

struct WriteOp {
    kind: WriteKind,
    force_sync: bool,
    effective_deadline: Instant,
    caller_wins: bool,
    reply: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
}

struct WriterLifecycle {
    /// Dropped to disconnect `shutdown_rx` and wake the writer thread out of
    /// idle waits or backoff sleeps immediately.
    shutdown_tx: Option<flume::Sender<()>>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

struct RocksWriter {
    tx: flume::Sender<WriteOp>,
    /// Fast-path shutdown indicator checked without locking `lifecycle`.
    shutting_down: Arc<AtomicBool>,
    /// Serializes shutdown and thread join between `shutdown()` and `Drop`.
    lifecycle: Arc<parking_lot::Mutex<WriterLifecycle>>,
}

/// Signals the dedicated writer thread to stop and waits for it to exit.
/// Safe to call repeatedly or concurrently from `shutdown()` and `Drop`.
fn stop_writer_blocking(
    shutting_down: &AtomicBool,
    lifecycle: &parking_lot::Mutex<WriterLifecycle>,
) {
    shutting_down.store(true, Ordering::Release);
    let mut guard = lifecycle.lock();
    guard.shutdown_tx.take();
    if let Some(handle) = guard.join_handle.take() {
        // Hold `guard` across `join()` so any concurrent `shutdown()` or
        // `Drop` waits until the writer has actually exited before
        // proceeding (e.g. to `cancel_all_background_work` or DB drop).
        // The writer thread never touches `lifecycle`, so this cannot deadlock.
        if let Err(err) = handle.join() {
            tracing::error!("rocksdb writer thread panicked: {err:?}");
        }
    }
}

/// Builds a concise OS thread name within Linux's 15-byte `TASK_COMM_LEN - 1`
/// limit, derived from the spool directory's leaf name (e.g. `rocks-wr-data`).
fn writer_thread_name(path: &Path) -> String {
    const MAX_LEN: usize = 15;
    const PREFIX: &str = "rocks-wr-";

    let Some(leaf) = path.file_name().and_then(|s| s.to_str()) else {
        return "rocks-wr".to_string();
    };
    if leaf.is_empty() {
        return "rocks-wr".to_string();
    }

    let mut name = String::with_capacity(MAX_LEN);
    name.push_str(PREFIX);
    for ch in leaf.chars() {
        if name.len() + ch.len_utf8() > MAX_LEN {
            break;
        }
        name.push(ch);
    }
    if name.len() == PREFIX.len() {
        "rocks-wr".to_string()
    } else {
        name
    }
}

fn build_write_batch(ops: &[WriteOp]) -> WriteBatch {
    let mut batch = WriteBatch::default();
    for op in ops {
        op.kind.apply(&mut batch);
    }
    batch
}

struct WriterLoop {
    db: Arc<DB>,
    db_path: PathBuf,
    health: Arc<Health>,
    store_deadline: Duration,
    max_batch_bytes: usize,
    max_batch_ops: usize,
    write_queue_capacity: usize,
    rx: flume::Receiver<WriteOp>,
    shutdown_rx: flume::Receiver<()>,
    /// FIFO queue of ops already dequeued from `rx` (overflow from batch size
    /// or `force_sync` boundaries, plus ops drained during `Incomplete`
    /// backoff so short deadlines expire promptly).
    pending: VecDeque<WriteOp>,
    batch_ops_metric: kumo_prometheus::prometheus::Histogram,
    queue_depth_metric: kumo_prometheus::prometheus::IntGauge,
}

impl WriterLoop {
    fn filter_op(&self, op: WriteOp, now: Instant) -> Option<WriteOp> {
        if op.reply.is_closed() {
            return None;
        }
        if self.health.is_active() {
            let _ = op.reply.send(Err(SpoolUnhealthyError.into()));
            return None;
        }
        if now >= op.effective_deadline {
            note_backpressure_timeout(&self.health, &self.db_path);
            let _ = op
                .reply
                .send(Err(timeout_err(self.store_deadline, op.caller_wins)));
            return None;
        }
        Some(op)
    }

    fn update_queue_depth(&self, in_batch: usize) {
        self.queue_depth_metric
            .set((in_batch + self.pending.len() + self.rx.len()) as i64);
    }

    fn fail_ops_shutdown(ops: impl IntoIterator<Item = WriteOp>) {
        for op in ops {
            let _ = op
                .reply
                .send(Err(anyhow::anyhow!("rocksdb spool is shutting down")));
        }
    }

    fn drain_on_shutdown(&mut self) {
        Self::fail_ops_shutdown(self.pending.drain(..));
        while let Ok(op) = self.rx.try_recv() {
            let _ = op
                .reply
                .send(Err(anyhow::anyhow!("rocksdb spool is shutting down")));
        }
        self.queue_depth_metric.set(0);
    }

    /// Blocks only when both `pending` and `rx` are empty (zero-linger),
    /// waking immediately on the next write op or shutdown signal.
    fn next_valid_op(&mut self) -> Option<WriteOp> {
        loop {
            if self.shutdown_rx.is_disconnected() {
                return None;
            }

            if let Some(op) = self.pending.pop_front() {
                if let Some(valid) = self.filter_op(op, Instant::now()) {
                    return Some(valid);
                }
                continue;
            }

            match self.rx.try_recv() {
                Ok(op) => {
                    if let Some(valid) = self.filter_op(op, Instant::now()) {
                        return Some(valid);
                    }
                    continue;
                }
                Err(flume::TryRecvError::Disconnected) => return None,
                Err(flume::TryRecvError::Empty) => {}
            }

            self.queue_depth_metric.set(0);

            enum WaitResult {
                Op(Result<WriteOp, flume::RecvError>),
                Shutdown,
            }

            let wake = flume::Selector::new()
                .recv(&self.rx, WaitResult::Op)
                .recv(&self.shutdown_rx, |_| WaitResult::Shutdown)
                .wait();

            match wake {
                WaitResult::Shutdown => return None,
                WaitResult::Op(Err(_)) => return None,
                WaitResult::Op(Ok(op)) => {
                    if self.shutdown_rx.is_disconnected() {
                        self.pending.push_front(op);
                        return None;
                    }
                    if let Some(valid) = self.filter_op(op, Instant::now()) {
                        return Some(valid);
                    }
                }
            }
        }
    }

    /// Non-blockingly drains additional compatible ops into a batch starting
    /// with `first`.  Stops at the first `force_sync` boundary or byte-budget
    /// overflow and stashes that op at the front of `pending` to preserve
    /// strict FIFO order.
    fn collect_batch(&mut self, first: WriteOp, now: Instant) -> (Vec<WriteOp>, bool) {
        let batch_sync = first.force_sync;
        let mut batch_bytes = first.kind.payload_bytes();
        let mut batch = Vec::with_capacity(self.max_batch_ops.min(64));
        batch.push(first);

        while batch.len() < self.max_batch_ops && batch_bytes < self.max_batch_bytes {
            let next = match self.pending.pop_front() {
                Some(op) => op,
                None => match self.rx.try_recv() {
                    Ok(op) => op,
                    Err(_) => break,
                },
            };

            let Some(op) = self.filter_op(next, now) else {
                continue;
            };

            let op_bytes = op.kind.payload_bytes();
            if op.force_sync != batch_sync
                || batch_bytes.saturating_add(op_bytes) > self.max_batch_bytes
            {
                self.pending.push_front(op);
                break;
            }

            batch_bytes = batch_bytes.saturating_add(op_bytes);
            batch.push(op);
        }

        (batch, batch_sync)
    }

    fn sweep_vec(&self, ops: Vec<WriteOp>, now: Instant) -> Vec<WriteOp> {
        let mut kept = Vec::with_capacity(ops.len());
        for op in ops {
            if let Some(valid) = self.filter_op(op, now) {
                kept.push(valid);
            }
        }
        kept
    }

    fn sweep_pending(&mut self, now: Instant) {
        let count = self.pending.len();
        for _ in 0..count {
            if let Some(op) = self.pending.pop_front() {
                if let Some(valid) = self.filter_op(op, now) {
                    self.pending.push_back(valid);
                }
            }
        }
    }

    fn drain_rx_into_pending_bounded(&mut self, now: Instant) {
        while self.pending.len() < self.write_queue_capacity {
            match self.rx.try_recv() {
                Ok(op) => {
                    if let Some(valid) = self.filter_op(op, now) {
                        self.pending.push_back(valid);
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn earliest_deadline(retrying: &[WriteOp], pending: &VecDeque<WriteOp>) -> Option<Instant> {
        retrying
            .iter()
            .chain(pending.iter())
            .map(|op| op.effective_deadline)
            .min()
    }

    /// Handles a non-`Incomplete` error from `db.write_opt`.
    /// Returns `false` if shutdown interrupted per-item fallback.
    fn handle_non_incomplete_error(
        &mut self,
        ops: Vec<WriteOp>,
        opts: &WriteOptions,
        err: rocksdb::Error,
    ) -> bool {
        if is_definitively_bad(&err) || ops.len() <= 1 {
            record_foreground_error(&self.health, &self.db_path, &err);
            for op in ops {
                let _ = op.reply.send(Err(err.clone().into()));
            }
            return true;
        }

        // Non-fatal error on a multi-op batch: fall back to per-item writes
        // so unaffected ops still commit and only the failing op(s) receive
        // errors.
        let mut iter = ops.into_iter();
        while let Some(op) = iter.next() {
            if self.shutdown_rx.is_disconnected() {
                Self::fail_ops_shutdown(std::iter::once(op).chain(iter));
                return false;
            }

            let Some(op) = self.filter_op(op, Instant::now()) else {
                continue;
            };

            let mut single = WriteBatch::default();
            op.kind.apply(&mut single);
            match self.db.write_opt(single, opts) {
                Ok(()) => {
                    self.batch_ops_metric.observe(1.0);
                    let _ = op.reply.send(Ok(()));
                }
                Err(single_err) if single_err.kind() == ErrorKind::Incomplete => {
                    let mut remaining = Vec::new();
                    remaining.push(op);
                    remaining.extend(iter);
                    for rem in remaining.into_iter().rev() {
                        self.pending.push_front(rem);
                    }
                    return true;
                }
                Err(single_err) => {
                    record_foreground_error(&self.health, &self.db_path, &single_err);
                    let _ = op.reply.send(Err(single_err.into()));
                }
            }
        }

        true
    }

    /// Commits a batch with `no_slowdown = true`, retrying on
    /// `ErrorKind::Incomplete` with exponential backoff until the batch
    /// commits, all ops expire/cancel, the health gate latches, or shutdown
    /// is signaled.  Returns `false` if interrupted by shutdown.
    fn execute_batch(&mut self, batch_ops: Vec<WriteOp>, force_sync: bool) -> bool {
        if self.health.is_active() {
            for op in batch_ops {
                let _ = op.reply.send(Err(SpoolUnhealthyError.into()));
            }
            self.update_queue_depth(0);
            return true;
        }

        let mut opts = WriteOptions::default();
        opts.set_sync(force_sync);
        opts.set_no_slowdown(true);

        self.update_queue_depth(batch_ops.len());

        match self.db.write_opt(build_write_batch(&batch_ops), &opts) {
            Ok(()) => {
                self.batch_ops_metric.observe(batch_ops.len() as f64);
                for op in batch_ops {
                    let _ = op.reply.send(Ok(()));
                }
                self.update_queue_depth(0);
                return true;
            }
            Err(err) if err.kind() == ErrorKind::Incomplete => {}
            Err(err) => {
                let keep_running = self.handle_non_incomplete_error(batch_ops, &opts, err);
                self.update_queue_depth(0);
                return keep_running;
            }
        }

        let mut retrying = batch_ops;
        let mut backoff = BACKOFF_INITIAL;

        loop {
            let now = Instant::now();
            let sleep_for = match Self::earliest_deadline(&retrying, &self.pending) {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(now);
                    backoff.min(remaining.max(BACKOFF_INITIAL))
                }
                None => backoff,
            };

            match self.shutdown_rx.recv_timeout(sleep_for) {
                Ok(()) | Err(flume::RecvTimeoutError::Disconnected) => {
                    Self::fail_ops_shutdown(retrying);
                    return false;
                }
                Err(flume::RecvTimeoutError::Timeout) => {}
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);

            let now = Instant::now();
            retrying = self.sweep_vec(retrying, now);
            self.sweep_pending(now);
            self.drain_rx_into_pending_bounded(now);
            self.update_queue_depth(retrying.len());

            if retrying.is_empty() {
                return true;
            }
            if self.shutdown_rx.is_disconnected() {
                Self::fail_ops_shutdown(retrying);
                return false;
            }

            match self.db.write_opt(build_write_batch(&retrying), &opts) {
                Ok(()) => {
                    self.batch_ops_metric.observe(retrying.len() as f64);
                    for op in retrying {
                        let _ = op.reply.send(Ok(()));
                    }
                    self.update_queue_depth(0);
                    return true;
                }
                Err(err) if err.kind() == ErrorKind::Incomplete => continue,
                Err(err) => {
                    let keep_running = self.handle_non_incomplete_error(retrying, &opts, err);
                    self.update_queue_depth(0);
                    return keep_running;
                }
            }
        }
    }

    fn run(mut self) {
        while let Some(first) = self.next_valid_op() {
            let (batch, force_sync) = self.collect_batch(first, Instant::now());
            if !self.execute_batch(batch, force_sync) {
                break;
            }
        }
        self.drain_on_shutdown();
    }
}

/// Initial sleep interval for the `store`/`remove` backpressure loop.
/// Chosen low enough that brief, sub-millisecond memtable backpressure
/// is caught with negligible added latency on the slow path.
const BACKOFF_INITIAL: Duration = Duration::from_micros(500);
/// Upper bound on the backpressure loop sleep interval.  Keeps the
/// load-shedding gate observable within a bounded window even during
/// a long wedge.
const BACKOFF_MAX: Duration = Duration::from_millis(50);

/// Selects the binding deadline for a backpressured write: the caller's
/// deadline when it falls before the `store_deadline` of the spool, otherwise
/// the spool deadline. Returns that deadline along with whether it was the
/// caller's.
fn select_effective_deadline(
    caller_deadline: Option<Instant>,
    spool_deadline: Instant,
) -> (Instant, bool) {
    match caller_deadline {
        Some(c) if c < spool_deadline => (c, true),
        _ => (spool_deadline, false),
    }
}

/// Builds the typed error for a backpressure deadline: the caller-provided
/// deadline when `caller_wins` is true, otherwise the spool's own
/// `store_deadline`.
fn timeout_err(store_deadline: Duration, caller_wins: bool) -> anyhow::Error {
    if caller_wins {
        SpoolCallerDeadlineExceeded.into()
    } else {
        SpoolBackpressureTimeout {
            deadline: store_deadline,
        }
        .into()
    }
}

/// Routes a backpressure timeout to the delayed latch path rather than
/// latching now: a load spike can exhaust the deadline on an intact
/// database, and the delay waits out that transient before latching. The
/// log fires only on the incident-starting transition (bounded to once per
/// incident, since a latched gate rejects writes before they reach this
/// path), not per timed-out write.
fn note_backpressure_timeout(health: &Health, db_path: &Path) {
    if health.record_foreground_error(false) {
        tracing::error!(
            "rocksdb at {}: a write timed out waiting for RocksDB to accept it. \
             This is the first sign of trouble in a new incident; it does not by \
             itself mean the spool has stopped accepting writes yet, but the \
             load-shedding gate will close {:?} from now, at which point ingress \
             will start rejecting traffic -- this happens even if no further \
             errors occur. Investigate disk I/O and space on this host, and check \
             the RocksDB LOG file in the spool directory for background errors.",
            db_path.display(),
            health.latch_duration(),
        );
    }
}

impl RocksSpool {
    /// Acquires a concurrency permit under the effective deadline, or reports
    /// the timeout as a backpressure incident and returns the typed error.
    /// Returns `None` when `permits` is `None`.
    async fn acquire_store_permit(
        &self,
        permits: Option<Arc<Semaphore>>,
        effective_deadline: Instant,
        caller_wins: bool,
    ) -> anyhow::Result<Option<OwnedSemaphorePermit>> {
        let Some(s) = permits else {
            return Ok(None);
        };
        match timeout_at(effective_deadline.into(), s.acquire_owned()).await {
            Ok(r) => Ok(Some(r?)),
            Err(_) => {
                note_backpressure_timeout(&self.health, self.db.path());
                Err(timeout_err(self.store_deadline, caller_wins))
            }
        }
    }

    /// Submits a write operation to the dedicated OS writer thread.
    ///
    /// Enforces `effective_deadline` via `timeout_at` only while acquiring
    /// optional semaphore permits and while enqueuing into the bounded
    /// channel.  Once enqueued, the writer thread exclusively owns deadline
    /// expiration so the caller never observes a timeout while RocksDB commits
    /// the write.
    async fn submit_write(
        &self,
        kind: WriteKind,
        force_sync: bool,
        caller_deadline: Option<Instant>,
        permits: Option<Arc<Semaphore>>,
    ) -> anyhow::Result<()> {
        // Gate at the top so that the load-shedding mirror affects every
        // store and remove, not just those that happen to hit backpressure.
        if self.health.is_active() {
            return Err(SpoolUnhealthyError.into());
        }
        if self.writer.shutting_down.load(Ordering::Acquire) {
            anyhow::bail!("rocksdb spool is shutting down");
        }

        let spool_deadline = Instant::now().saturating_add(self.store_deadline);
        let (effective_deadline, caller_wins) =
            select_effective_deadline(caller_deadline, spool_deadline);

        if Instant::now() >= effective_deadline {
            note_backpressure_timeout(&self.health, self.db.path());
            return Err(timeout_err(self.store_deadline, caller_wins));
        }

        let _permit = self
            .acquire_store_permit(permits, effective_deadline, caller_wins)
            .await?;

        if self.health.is_active() {
            return Err(SpoolUnhealthyError.into());
        }
        if self.writer.shutting_down.load(Ordering::Acquire) {
            anyhow::bail!("rocksdb spool is shutting down");
        }

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let op = WriteOp {
            kind,
            force_sync,
            effective_deadline,
            caller_wins,
            reply: reply_tx,
        };

        match timeout_at(effective_deadline.into(), self.writer.tx.send_async(op)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => anyhow::bail!("rocksdb spool is shutting down"),
            Err(_) => {
                note_backpressure_timeout(&self.health, self.db.path());
                return Err(timeout_err(self.store_deadline, caller_wins));
            }
        }

        match reply_rx.await {
            Ok(result) => result,
            Err(_) => anyhow::bail!("rocksdb spool is shutting down"),
        }
    }

    pub fn new(
        path: &Path,
        flush: bool,
        params: Option<RocksSpoolParams>,
        runtime: Handle,
    ) -> anyhow::Result<Self> {
        let mut opts = Options::default();
        opts.set_use_fsync(flush);
        opts.create_if_missing(true);
        // The default is 1000, which is a bit high
        opts.set_keep_log_file_num(10);

        let p = params.unwrap_or_default();
        p.validate()?;
        let policy = Policy {
            latch_duration: p.error_latch_duration,
            unlatch_duration: p.error_unlatch_duration,
            allow_unlatch: p.allow_error_unlatch,
        };
        policy.validate()?;
        if let Some(i) = p.increase_parallelism {
            opts.increase_parallelism(i);
        }
        if let Some(i) = p.optimize_level_style_compaction {
            opts.optimize_level_style_compaction(i);
        }
        if let Some(i) = p.optimize_universal_style_compaction {
            opts.optimize_universal_style_compaction(i);
        }
        if let Some(i) = p.compaction_readahead_size {
            opts.set_compaction_readahead_size(i);
        }
        if let Some(i) = p.max_open_files {
            opts.set_max_open_files(i as _);
        }
        if let Some(i) = p.write_buffer_size {
            opts.set_write_buffer_size(i);
        }
        if let Some(i) = p.level0_stop_writes_trigger {
            opts.set_level_zero_stop_writes_trigger(i);
        }
        if let Some(i) = p.memtable_huge_page_size {
            opts.set_memtable_huge_page_size(i);
        }
        opts.set_paranoid_checks(p.paranoid_checks);
        opts.set_level_compaction_dynamic_level_bytes(p.level_compaction_dynamic_level_bytes);
        opts.set_compression_type(p.compression_type.into());
        opts.set_log_level(p.log_level.into());
        opts.set_log_file_time_to_roll(p.log_file_time_to_roll.as_secs() as usize);
        opts.set_delete_obsolete_files_period_micros(p.obsolete_files_period.as_micros() as u64);

        let limit_concurrent_stores = p
            .limit_concurrent_stores
            .map(|n| Arc::new(Semaphore::new(n)));
        let limit_concurrent_loads = p
            .limit_concurrent_loads
            .map(|n| Arc::new(Semaphore::new(n)));
        let limit_concurrent_removes = p
            .limit_concurrent_removes
            .map(|n| Arc::new(Semaphore::new(n)));

        // Ensure the directory exists so we can probe it before opening.
        // Create it the way RocksDB would (mkdir 0755, subject to umask)
        // so our pre-creation is indistinguishable from letting RocksDB
        // create it; RocksDB has no option that influences this mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(path)
                .with_context(|| format!("creating spool directory {}", path.display()))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(path)
            .with_context(|| format!("creating spool directory {}", path.display()))?;

        // Catch a split real/effective identity meeting an over-restrictive
        // directory before RocksDB silently corrupts itself and later fails
        // with an opaque "wal_dir contains existing log file" error.
        dir_probe::probe_directory(path)
            .with_context(|| format!("spool directory {} is not usable", path.display()))?;

        let db = Arc::new(DB::open(&opts, path)?);
        let path_label = format!("{}", path.display());
        // Baseline at zero: every error on this DB instance, including one
        // from startup work performed by DB::open itself, can start an
        // incident.
        let health = Arc::new(Health::new(0, policy, path_label.clone()));
        let store_deadline = p.store_deadline;

        let batch_ops_metric = WRITE_BATCH_OPS
            .get_metric_with_label_values(&[path_label.as_str()])
            .unwrap();
        let queue_depth_metric = WRITE_QUEUE_DEPTH
            .get_metric_with_label_values(&[path_label.as_str()])
            .unwrap();
        queue_depth_metric.set(0);

        let (write_tx, write_rx) = flume::bounded(p.write_queue_capacity);
        let (shutdown_tx, shutdown_rx) = flume::bounded(1);
        let writer_loop = WriterLoop {
            db: Arc::clone(&db),
            db_path: db.path().to_owned(),
            health: Arc::clone(&health),
            store_deadline,
            max_batch_bytes: p.write_batch_max_bytes,
            max_batch_ops: p.write_batch_max_ops,
            write_queue_capacity: p.write_queue_capacity,
            rx: write_rx,
            shutdown_rx,
            pending: VecDeque::new(),
            batch_ops_metric,
            queue_depth_metric,
        };
        let thread_name = writer_thread_name(path);
        let join_handle = std::thread::Builder::new()
            .name(thread_name.clone())
            .spawn(move || writer_loop.run())
            .with_context(|| format!("spawning RocksDB writer thread '{thread_name}'"))?;

        let writer = RocksWriter {
            tx: write_tx,
            shutting_down: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::new(parking_lot::Mutex::new(WriterLifecycle {
                shutdown_tx: Some(shutdown_tx),
                join_handle: Some(join_handle),
            })),
        };

        tokio::spawn(metrics_monitor(
            Arc::downgrade(&db),
            Arc::downgrade(&health),
            path_label,
        ));

        Ok(Self {
            db,
            runtime,
            limit_concurrent_stores,
            limit_concurrent_loads,
            limit_concurrent_removes,
            health,
            store_deadline,
            writer,
        })
    }
}

#[async_trait]
impl Spool for RocksSpool {
    async fn load(&self, id: SpoolId) -> anyhow::Result<Vec<u8>> {
        let permit = match self.limit_concurrent_loads.clone() {
            Some(s) => Some(s.acquire_owned().await?),
            None => None,
        };
        let db = self.db.clone();
        let health = self.health.clone();
        let db_path: PathBuf = self.db.path().to_owned();
        tokio::task::Builder::new()
            .name("rocksdb load")
            .spawn_blocking_on(
                move || {
                    let result = match db.get(id.as_bytes()) {
                        Ok(Some(v)) => v,
                        Ok(None) => {
                            drop(permit);
                            anyhow::bail!("no such key {id}");
                        }
                        Err(err) => {
                            // Count read failures explicitly, since
                            // background-error sampling cannot detect a failed
                            // read.
                            record_foreground_error(&health, &db_path, &err);
                            drop(permit);
                            return Err(err.into());
                        }
                    };
                    drop(permit);
                    Ok(result)
                },
                &self.runtime,
            )?
            .await?
    }

    async fn store(
        &self,
        id: SpoolId,
        data: Arc<Box<[u8]>>,
        force_sync: bool,
        deadline: Option<Instant>,
    ) -> anyhow::Result<()> {
        self.submit_write(
            WriteKind::Put { id, data },
            force_sync,
            deadline,
            self.limit_concurrent_stores.clone(),
        )
        .await
    }

    async fn remove(&self, id: SpoolId) -> anyhow::Result<()> {
        self.submit_write(
            WriteKind::Delete { id },
            false,
            None,
            self.limit_concurrent_removes.clone(),
        )
        .await
    }

    async fn cleanup(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn compact(&self) -> anyhow::Result<()> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            db.flush()?;
            // Force bottommost-level compaction so the entire keyspace
            // is rewritten; without this, single-level layouts cause
            // the call to be a no-op even when there are missing files
            // that we'd want to surface as errors.
            let mut opts = CompactOptions::default();
            opts.set_bottommost_level_compaction(BottommostLevelCompaction::Force);
            opts.set_exclusive_manual_compaction(true);
            db.compact_range_opt::<&[u8], &[u8]>(None, None, &opts);
            // compact_range itself does not return errors -- wait_for_compact
            // does, and is what surfaces background failures (e.g. a
            // missing SST encountered during compaction) to the caller.
            let wait_opts = WaitForCompactOptions::default();
            db.wait_for_compact(&wait_opts)?;
            Ok(())
        })
        .await?
    }

    async fn shutdown(&self) -> anyhow::Result<()> {
        let shutting_down = self.writer.shutting_down.clone();
        let lifecycle = self.writer.lifecycle.clone();
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            stop_writer_blocking(&shutting_down, &lifecycle);
            db.cancel_all_background_work(true);
        })
        .await?;
        Ok(())
    }

    fn unhealthy_reason(&self) -> Option<&'static str> {
        if self.health.is_active() {
            Some("the spool is not accepting writes")
        } else {
            None
        }
    }

    async fn advise_low_memory(&self) -> anyhow::Result<isize> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let usage_before = match get_memory_usage_stats(Some(&[&db]), None) {
                Ok(stats) => {
                    let stats: Stats = stats.into();
                    tracing::debug!("pre-flush: {stats:#?}");
                    stats.total()
                }
                Err(err) => {
                    tracing::error!("error getting stats: {err:#}");
                    0
                }
            };

            if let Err(err) = db.flush() {
                tracing::error!("error flushing memory: {err:#}");
            }

            let usage_after = match get_memory_usage_stats(Some(&[&db]), None) {
                Ok(stats) => {
                    let stats: Stats = stats.into();
                    tracing::debug!("post-flush: {stats:#?}");
                    stats.total()
                }
                Err(err) => {
                    tracing::error!("error getting stats: {err:#}");
                    0
                }
            };

            Ok(usage_before - usage_after)
        })
        .await?
    }

    fn enumerate(
        &self,
        sender: Sender<SpoolEntry>,
        start_time: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let db = Arc::clone(&self.db);
        let health = self.health.clone();
        let db_path: PathBuf = self.db.path().to_owned();
        tokio::task::Builder::new()
            .name("rocksdb enumerate")
            .spawn_blocking_on(
                move || {
                    let iter = db.iterator(IteratorMode::Start);
                    for entry in iter {
                        let (key, value) = match entry {
                            Ok(e) => e,
                            Err(err) => {
                                // Iterator errors typically indicate a
                                // missing or corrupt SST file
                                // discovered while walking the
                                // keyspace.  Feed into the foreground
                                // error machinery so the gate latches
                                // (immediately for IOError /
                                // Corruption) and abort the
                                // enumeration.
                                record_foreground_error(&health, &db_path, &err);
                                return Err(err.into());
                            }
                        };
                        let id = SpoolId::from_slice(&key)
                            .ok_or_else(|| anyhow::anyhow!("invalid spool id {key:?}"))?;

                        if id.created() >= start_time {
                            // Entries created since we started must have
                            // landed there after we started and are thus
                            // not eligible for discovery via enumeration
                            continue;
                        }

                        sender
                            .send(SpoolEntry::Item {
                                id,
                                data: value.to_vec(),
                            })
                            .map_err(|err| {
                                anyhow::anyhow!("failed to send SpoolEntry for {id}: {err:#}")
                            })?;
                    }
                    Ok::<(), anyhow::Error>(())
                },
                &self.runtime,
            )?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn after(base: Instant, delay: Duration) -> Instant {
        base.checked_add(delay)
            .expect("test instant is representable")
    }
    use k9::assert_equal;

    /// The caller's deadline binds only when it is sooner than the spool's own
    /// `store_deadline`. The returned flag indicates whether the caller's
    /// deadline was selected.
    #[test]
    fn effective_deadline_prefers_the_sooner_caller_deadline() {
        let base = Instant::now();
        let spool = after(base, Duration::from_secs(10));

        let sooner = after(base, Duration::from_secs(1));
        assert_equal!(
            select_effective_deadline(Some(sooner), spool),
            (sooner, true)
        );

        let later = after(base, Duration::from_secs(20));
        assert_equal!(
            select_effective_deadline(Some(later), spool),
            (spool, false)
        );

        assert_equal!(select_effective_deadline(None, spool), (spool, false));
    }

    #[tokio::test]
    async fn rocks_spool() -> anyhow::Result<()> {
        let location = tempfile::tempdir()?;
        let spool = RocksSpool::new(location.path(), false, None, Handle::current())?;

        {
            let id1 = SpoolId::new();

            // Can't load an entry that doesn't exist
            assert_eq!(
                format!("{:#}", spool.load(id1).await.unwrap_err()),
                format!("no such key {id1}")
            );
        }

        // Insert some entries
        let mut ids = vec![];
        for i in 0..100 {
            let id = SpoolId::new();
            spool
                .store(
                    id,
                    Arc::new(format!("I am {i}").as_bytes().to_vec().into_boxed_slice()),
                    false,
                    None,
                )
                .await?;
            ids.push(id);
        }

        // Verify that we can load those entries
        for (i, &id) in ids.iter().enumerate() {
            let data = spool.load(id).await?;
            let text = String::from_utf8(data)?;
            assert_eq!(text, format!("I am {i}"));
        }

        {
            // Verify that we can enumerate them
            let (tx, rx) = flume::bounded(32);
            spool.enumerate(tx, DateTime::now())?;
            let mut count = 0;

            while let Ok(item) = rx.recv_async().await {
                match item {
                    SpoolEntry::Item { id, data } => {
                        let i = ids
                            .iter()
                            .position(|&item| item == id)
                            .ok_or_else(|| anyhow::anyhow!("{id} not found in ids!"))?;

                        let text = String::from_utf8(data)?;
                        assert_eq!(text, format!("I am {i}"));

                        spool.remove(id).await?;
                        // Can't load an entry that we just removed
                        assert_eq!(
                            format!("{:#}", spool.load(id).await.unwrap_err()),
                            format!("no such key {id}")
                        );
                        count += 1;
                    }
                    SpoolEntry::Corrupt { id, error } => {
                        anyhow::bail!("Corrupt: {id}: {error}");
                    }
                }
            }

            assert_eq!(count, 100);
        }

        // Now that we've removed the files, try enumerating again.
        // We expect to receive no entries.
        // Do it a couple of times to verify that none of the cleanup
        // stuff that happens in enumerate breaks the directory
        // structure
        for _ in 0..2 {
            // Verify that we can enumerate them
            let (tx, rx) = flume::bounded(32);
            spool.enumerate(tx, DateTime::now())?;
            let mut unexpected = vec![];

            while let Ok(item) = rx.recv_async().await {
                match item {
                    SpoolEntry::Item { id, .. } | SpoolEntry::Corrupt { id, .. } => {
                        unexpected.push(id)
                    }
                }
            }

            assert_eq!(unexpected.len(), 0);
        }

        Ok(())
    }

    fn test_payload(bytes: &[u8]) -> Arc<Box<[u8]>> {
        Arc::new(bytes.to_vec().into_boxed_slice())
    }

    fn make_test_writer_loop(
        path: &Path,
        max_batch_bytes: usize,
        max_batch_ops: usize,
        write_queue_capacity: usize,
    ) -> anyhow::Result<(
        WriterLoop,
        flume::Sender<WriteOp>,
        flume::Sender<()>,
        Arc<DB>,
    )> {
        let mut opts = Options::default();
        opts.create_if_missing(true);
        let db = Arc::new(DB::open(&opts, path)?);
        let path_label = format!("{}", path.display());
        let health = Arc::new(Health::new(
            0,
            Policy {
                latch_duration: Duration::from_secs(15),
                unlatch_duration: Duration::from_secs(60),
                allow_unlatch: true,
            },
            path_label.clone(),
        ));
        let (tx, rx) = flume::bounded(write_queue_capacity);
        let (shutdown_tx, shutdown_rx) = flume::bounded(1);
        let batch_ops_metric = WRITE_BATCH_OPS
            .get_metric_with_label_values(&[path_label.as_str()])
            .unwrap();
        let queue_depth_metric = WRITE_QUEUE_DEPTH
            .get_metric_with_label_values(&[path_label.as_str()])
            .unwrap();
        let writer = WriterLoop {
            db: Arc::clone(&db),
            db_path: db.path().to_owned(),
            health,
            store_deadline: Duration::from_secs(30),
            max_batch_bytes,
            max_batch_ops,
            write_queue_capacity,
            rx,
            shutdown_rx,
            pending: VecDeque::new(),
            batch_ops_metric,
            queue_depth_metric,
        };
        Ok((writer, tx, shutdown_tx, db))
    }

    #[test]
    fn writer_thread_name_respects_linux_limit() {
        assert_equal!(
            writer_thread_name(Path::new("/var/spool/kumo/data")),
            "rocks-wr-data"
        );
        assert_equal!(
            writer_thread_name(Path::new("/var/spool/kumo/meta")),
            "rocks-wr-meta"
        );
        assert_equal!(writer_thread_name(Path::new("/")), "rocks-wr");

        let long_name = writer_thread_name(Path::new("/var/spool/kumo/very-long-spool-directory"));
        assert!(long_name.len() <= 15);
        assert_equal!(long_name, "rocks-wr-very-l");

        // Multi-byte UTF-8 leaf must truncate cleanly on a char boundary within 15 bytes.
        let utf8_name = writer_thread_name(Path::new("/tmp/\u{1f680}\u{1f680}\u{1f680}"));
        assert!(utf8_name.len() <= 15);
        assert_equal!(utf8_name, "rocks-wr-\u{1f680}");
    }

    #[tokio::test]
    async fn concurrent_store_and_remove_coalescing_and_fifo_order() -> anyhow::Result<()> {
        let location = tempfile::tempdir()?;
        let spool = Arc::new(RocksSpool::new(
            location.path(),
            false,
            None,
            Handle::current(),
        )?);

        // Pre-populate entries to remove concurrently with new stores.
        let mut to_remove = Vec::new();
        for i in 0..32 {
            let id = SpoolId::new();
            spool
                .store(id, test_payload(format!("old-{i}").as_bytes()), false, None)
                .await?;
            to_remove.push(id);
        }

        // Launch 64 concurrent stores and 32 concurrent removes.
        let mut store_ids = Vec::new();
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..64 {
            let id = SpoolId::new();
            store_ids.push((id, format!("new-{i}")));
            let spool = Arc::clone(&spool);
            join_set.spawn(async move {
                spool
                    .store(id, test_payload(format!("new-{i}").as_bytes()), false, None)
                    .await
            });
        }
        for id in to_remove.iter().copied() {
            let spool = Arc::clone(&spool);
            join_set.spawn(async move { spool.remove(id).await });
        }
        while let Some(res) = join_set.join_next().await {
            res??;
        }

        for (id, expected) in &store_ids {
            let data = spool.load(*id).await?;
            assert_equal!(String::from_utf8(data)?, expected.as_str());
        }
        for id in &to_remove {
            assert!(spool.load(*id).await.is_err());
        }
        spool.shutdown().await?;

        // Verify strict same-key FIFO ordering across batch byte-budget splits:
        // Put(k, v1) + Delete(k) fit in batch 1, Put(k, v2) spills into batch 2.
        let fifo_dir = tempfile::tempdir()?;
        let (mut writer, tx, _shutdown_tx, db) =
            make_test_writer_loop(fifo_dir.path(), 700, 64, 16)?;
        let now = Instant::now();
        let deadline = after(now, Duration::from_secs(30));
        let key = SpoolId::new();
        let v1 = vec![b'a'; 600];
        let v2 = vec![b'b'; 600];

        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let (tx3, rx3) = tokio::sync::oneshot::channel();
        tx.send(WriteOp {
            kind: WriteKind::Put {
                id: key,
                data: test_payload(&v1),
            },
            force_sync: false,
            effective_deadline: deadline,
            caller_wins: false,
            reply: tx1,
        })?;
        tx.send(WriteOp {
            kind: WriteKind::Delete { id: key },
            force_sync: false,
            effective_deadline: deadline,
            caller_wins: false,
            reply: tx2,
        })?;
        tx.send(WriteOp {
            kind: WriteKind::Put {
                id: key,
                data: test_payload(&v2),
            },
            force_sync: false,
            effective_deadline: deadline,
            caller_wins: false,
            reply: tx3,
        })?;

        // Batch 1 coalesces Put(v1) (616B) + Delete (16B) = 632B <= 700B; Put(v2) spills.
        let first = writer.next_valid_op().expect("first op");
        let (batch1, sync1) = writer.collect_batch(first, now);
        assert_equal!(batch1.len(), 2);
        assert_equal!(sync1, false);
        assert!(writer.execute_batch(batch1, sync1));
        assert!(db.get(key.as_bytes())?.is_none());

        // Batch 2 applies the spilled Put(v2).
        let second = writer.next_valid_op().expect("second op");
        let (batch2, sync2) = writer.collect_batch(second, now);
        assert_equal!(batch2.len(), 1);
        assert_equal!(sync2, false);
        assert!(writer.execute_batch(batch2, sync2));

        rx1.await??;
        rx2.await??;
        rx3.await??;
        assert_equal!(db.get(key.as_bytes())?, Some(v2));

        Ok(())
    }

    #[tokio::test]
    async fn force_sync_isolation_and_group_commit() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut writer, tx, _shutdown_tx, db) =
            make_test_writer_loop(dir.path(), 512 * 1024, 64, 16)?;
        let now = Instant::now();
        let deadline = after(now, Duration::from_secs(30));

        let k1 = SpoolId::new();
        let k2 = SpoolId::new();
        let k3 = SpoolId::new();
        let k4 = SpoolId::new();

        let mut receivers = Vec::new();
        let enqueue = |kind: WriteKind, force_sync: bool, receivers: &mut Vec<_>| {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(WriteOp {
                kind,
                force_sync,
                effective_deadline: deadline,
                caller_wins: false,
                reply: reply_tx,
            })
            .unwrap();
            receivers.push(reply_rx);
        };

        // Queue: [non-sync, non-sync, sync, sync, non-sync delete of k1]
        enqueue(
            WriteKind::Put {
                id: k1,
                data: test_payload(b"v1"),
            },
            false,
            &mut receivers,
        );
        enqueue(
            WriteKind::Put {
                id: k2,
                data: test_payload(b"v2"),
            },
            false,
            &mut receivers,
        );
        enqueue(
            WriteKind::Put {
                id: k3,
                data: test_payload(b"v3"),
            },
            true,
            &mut receivers,
        );
        enqueue(
            WriteKind::Put {
                id: k4,
                data: test_payload(b"v4"),
            },
            true,
            &mut receivers,
        );
        enqueue(WriteKind::Delete { id: k1 }, false, &mut receivers);

        // Batch 1: the two non-sync puts only.
        let first = writer.next_valid_op().unwrap();
        let (batch1, sync1) = writer.collect_batch(first, now);
        assert_equal!(batch1.len(), 2);
        assert_equal!(sync1, false);
        assert!(writer.execute_batch(batch1, sync1));

        // Batch 2: the two force_sync puts group-committed together.
        let second = writer.next_valid_op().unwrap();
        let (batch2, sync2) = writer.collect_batch(second, now);
        assert_equal!(batch2.len(), 2);
        assert_equal!(sync2, true);
        assert!(writer.execute_batch(batch2, sync2));

        // Batch 3: the trailing non-sync delete (never reordered ahead of sync ops).
        let third = writer.next_valid_op().unwrap();
        let (batch3, sync3) = writer.collect_batch(third, now);
        assert_equal!(batch3.len(), 1);
        assert_equal!(sync3, false);
        assert!(writer.execute_batch(batch3, sync3));

        for rx in receivers {
            rx.await??;
        }
        assert!(db.get(k1.as_bytes())?.is_none());
        assert_equal!(db.get(k2.as_bytes())?, Some(b"v2".to_vec()));
        assert_equal!(db.get(k3.as_bytes())?, Some(b"v3".to_vec()));
        assert_equal!(db.get(k4.as_bytes())?, Some(b"v4".to_vec()));

        // End-to-end concurrent mixed force_sync=true/false stores on RocksSpool.
        let e2e_dir = tempfile::tempdir()?;
        let spool = Arc::new(RocksSpool::new(
            e2e_dir.path(),
            false,
            None,
            Handle::current(),
        )?);
        let mut expected = Vec::new();
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..24 {
            let id = SpoolId::new();
            let force_sync = i % 2 == 0;
            let payload = format!("mixed-{i}");
            expected.push((id, payload.clone()));
            let spool = Arc::clone(&spool);
            join_set.spawn(async move {
                spool
                    .store(id, test_payload(payload.as_bytes()), force_sync, None)
                    .await
            });
        }
        while let Some(res) = join_set.join_next().await {
            res??;
        }
        for (id, payload) in expected {
            assert_equal!(String::from_utf8(spool.load(id).await?)?, payload);
        }
        spool.shutdown().await?;

        Ok(())
    }

    #[tokio::test]
    async fn oversized_single_store_exceeding_max_batch_bytes_succeeds() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let params = RocksSpoolParams {
            write_batch_max_bytes: 64,
            ..Default::default()
        };
        let spool = RocksSpool::new(dir.path(), false, Some(params), Handle::current())?;

        let big_id = SpoolId::new();
        let big_payload = vec![0xAB; 4096];
        spool
            .store(big_id, test_payload(&big_payload), false, None)
            .await?;

        let small_id = SpoolId::new();
        spool
            .store(small_id, test_payload(b"ok"), false, None)
            .await?;

        assert_equal!(spool.load(big_id).await?, big_payload);
        assert_equal!(spool.load(small_id).await?, b"ok".to_vec());
        spool.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn write_batch_max_ops_one_disables_coalescing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path_label = format!("{}", dir.path().display());
        let params = RocksSpoolParams {
            write_batch_max_ops: 1,
            ..Default::default()
        };
        let spool = Arc::new(RocksSpool::new(
            dir.path(),
            false,
            Some(params),
            Handle::current(),
        )?);

        let mut ids = Vec::new();
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..20 {
            let id = SpoolId::new();
            ids.push(id);
            let spool = Arc::clone(&spool);
            join_set.spawn(async move {
                spool
                    .store(id, test_payload(format!("op-{i}").as_bytes()), false, None)
                    .await
            });
        }
        while let Some(res) = join_set.join_next().await {
            res??;
        }
        for &id in &ids {
            spool.remove(id).await?;
        }

        let hist = WRITE_BATCH_OPS
            .get_metric_with_label_values(&[path_label.as_str()])
            .unwrap();
        assert_equal!(hist.get_sample_count(), 40);
        assert_equal!(hist.get_sample_sum(), 40.0);

        spool.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_caller_is_skipped_and_not_committed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let spool = RocksSpool::new(dir.path(), false, None, Handle::current())?;

        // Enqueue an op whose reply receiver has already been dropped (simulating
        // a caller future dropped before the writer commits it), followed by a
        // normal store that serves as a strict FIFO fence.
        let cancelled_id = SpoolId::new();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        drop(reply_rx);
        spool
            .writer
            .tx
            .send_async(WriteOp {
                kind: WriteKind::Put {
                    id: cancelled_id,
                    data: test_payload(b"must-not-be-written"),
                },
                force_sync: false,
                effective_deadline: Instant::now().saturating_add(Duration::from_secs(30)),
                caller_wins: false,
                reply: reply_tx,
            })
            .await
            .unwrap();

        let sentinel_id = SpoolId::new();
        spool
            .store(sentinel_id, test_payload(b"committed"), false, None)
            .await?;

        assert_equal!(spool.load(sentinel_id).await?, b"committed".to_vec());
        assert_equal!(
            format!("{:#}", spool.load(cancelled_id).await.unwrap_err()),
            format!("no such key {cancelled_id}")
        );

        spool.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn expired_deadlines_distinguish_caller_and_spool_and_sweep_pending() -> anyhow::Result<()>
    {
        // 1. Caller deadline already elapsed -> SpoolCallerDeadlineExceeded.
        let dir = tempfile::tempdir()?;
        let spool = RocksSpool::new(dir.path(), false, None, Handle::current())?;
        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);

        let id1 = SpoolId::new();
        let err = spool
            .store(id1, test_payload(b"too-late"), false, Some(past))
            .await
            .unwrap_err();
        assert!(err.root_cause().is::<SpoolCallerDeadlineExceeded>());
        assert!(spool.load(id1).await.is_err());

        // 2. Expired inside the writer thread itself: verify both caller_wins
        //    and spool-deadline error types without committing either key.
        let id2 = SpoolId::new();
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        spool
            .writer
            .tx
            .send_async(WriteOp {
                kind: WriteKind::Put {
                    id: id2,
                    data: test_payload(b"writer-caller-expired"),
                },
                force_sync: false,
                effective_deadline: past,
                caller_wins: true,
                reply: tx2,
            })
            .await
            .unwrap();
        let err = rx2.await?.unwrap_err();
        assert!(err.root_cause().is::<SpoolCallerDeadlineExceeded>());
        assert!(spool.load(id2).await.is_err());

        let id3 = SpoolId::new();
        let (tx3, rx3) = tokio::sync::oneshot::channel();
        spool
            .writer
            .tx
            .send_async(WriteOp {
                kind: WriteKind::Put {
                    id: id3,
                    data: test_payload(b"writer-spool-expired"),
                },
                force_sync: false,
                effective_deadline: past,
                caller_wins: false,
                reply: tx3,
            })
            .await
            .unwrap();
        let err = rx3.await?.unwrap_err();
        assert!(err.root_cause().is::<SpoolBackpressureTimeout>());
        assert!(spool.load(id3).await.is_err());
        spool.shutdown().await?;

        // 3. Zero store_deadline expires with SpoolBackpressureTimeout.
        let zero_dir = tempfile::tempdir()?;
        let zero_spool = RocksSpool::new(
            zero_dir.path(),
            false,
            Some(RocksSpoolParams {
                store_deadline: Duration::ZERO,
                ..Default::default()
            }),
            Handle::current(),
        )?;
        let id4 = SpoolId::new();
        let err = zero_spool
            .store(id4, test_payload(b"spool-timeout"), false, None)
            .await
            .unwrap_err();
        assert!(err.root_cause().is::<SpoolBackpressureTimeout>());
        assert!(zero_spool.load(id4).await.is_err());
        zero_spool.shutdown().await?;

        // 4. Backoff sweep evicts expired & cancelled ops behind a long-deadline
        //    op in both `retrying` and `pending`/`rx`.
        let sweep_dir = tempfile::tempdir()?;
        let (mut writer, tx, _shutdown_tx, _db) =
            make_test_writer_loop(sweep_dir.path(), 512 * 1024, 64, 16)?;
        let base = Instant::now();
        let long_deadline = after(base, Duration::from_secs(30));
        let short_deadline = after(base, Duration::from_millis(10));
        let check_now = after(base, Duration::from_millis(20));

        let (long_tx, _long_rx) = tokio::sync::oneshot::channel();
        let (short_retrying_tx, short_retrying_rx) = tokio::sync::oneshot::channel();
        let (short_queued_tx, short_queued_rx) = tokio::sync::oneshot::channel();
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        drop(cancelled_rx);

        let retrying = vec![
            WriteOp {
                kind: WriteKind::Put {
                    id: SpoolId::new(),
                    data: test_payload(b"long"),
                },
                force_sync: false,
                effective_deadline: long_deadline,
                caller_wins: false,
                reply: long_tx,
            },
            WriteOp {
                kind: WriteKind::Put {
                    id: SpoolId::new(),
                    data: test_payload(b"short-in-batch"),
                },
                force_sync: false,
                effective_deadline: short_deadline,
                caller_wins: true,
                reply: short_retrying_tx,
            },
        ];
        tx.send(WriteOp {
            kind: WriteKind::Put {
                id: SpoolId::new(),
                data: test_payload(b"short-queued"),
            },
            force_sync: false,
            effective_deadline: short_deadline,
            caller_wins: true,
            reply: short_queued_tx,
        })?;
        tx.send(WriteOp {
            kind: WriteKind::Put {
                id: SpoolId::new(),
                data: test_payload(b"cancelled-queued"),
            },
            force_sync: false,
            effective_deadline: long_deadline,
            caller_wins: false,
            reply: cancelled_tx,
        })?;

        let kept = writer.sweep_vec(retrying, check_now);
        writer.sweep_pending(check_now);
        writer.drain_rx_into_pending_bounded(check_now);

        assert_equal!(kept.len(), 1);
        assert_equal!(writer.pending.len(), 0);
        assert!(short_retrying_rx
            .await?
            .unwrap_err()
            .root_cause()
            .is::<SpoolCallerDeadlineExceeded>());
        assert!(short_queued_rx
            .await?
            .unwrap_err()
            .root_cause()
            .is::<SpoolCallerDeadlineExceeded>());

        Ok(())
    }

    #[tokio::test]
    async fn health_gate_latched_returns_spool_unhealthy_immediately() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let spool = RocksSpool::new(dir.path(), false, None, Handle::current())?;

        let existing = SpoolId::new();
        spool
            .store(existing, test_payload(b"keep"), false, None)
            .await?;

        // Latch the gate immediately via a fatal foreground error.
        assert!(spool.health.record_foreground_error(true));
        assert!(spool.unhealthy_reason().is_some());

        // Fast-path store/remove rejection on caller side.
        let blocked_id = SpoolId::new();
        let err = spool
            .store(blocked_id, test_payload(b"nope"), false, None)
            .await
            .unwrap_err();
        assert!(err.root_cause().is::<SpoolUnhealthyError>());
        assert!(spool.load(blocked_id).await.is_err());

        let err = spool.remove(existing).await.unwrap_err();
        assert!(err.root_cause().is::<SpoolUnhealthyError>());
        assert_equal!(spool.load(existing).await?, b"keep".to_vec());

        // Writer-side gate rejection for an op already in the channel.
        let queued_id = SpoolId::new();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        spool
            .writer
            .tx
            .send_async(WriteOp {
                kind: WriteKind::Put {
                    id: queued_id,
                    data: test_payload(b"queued-unhealthy"),
                },
                force_sync: false,
                effective_deadline: Instant::now().saturating_add(Duration::from_secs(30)),
                caller_wins: false,
                reply: reply_tx,
            })
            .await
            .unwrap();
        let err = reply_rx.await?.unwrap_err();
        assert!(err.root_cause().is::<SpoolUnhealthyError>());
        assert!(spool.load(queued_id).await.is_err());

        spool.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn validation_rejects_zero_writer_params() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;

        let err = RocksSpool::new(
            dir.path(),
            false,
            Some(RocksSpoolParams {
                write_batch_max_bytes: 0,
                ..Default::default()
            }),
            Handle::current(),
        )
        .err()
        .expect("write_batch_max_bytes = 0 must fail");
        assert!(format!("{err:#}").contains("write_batch_max_bytes"));

        let err = RocksSpool::new(
            dir.path(),
            false,
            Some(RocksSpoolParams {
                write_batch_max_ops: 0,
                ..Default::default()
            }),
            Handle::current(),
        )
        .err()
        .expect("write_batch_max_ops = 0 must fail");
        assert!(format!("{err:#}").contains("write_batch_max_ops"));

        let err = RocksSpool::new(
            dir.path(),
            false,
            Some(RocksSpoolParams {
                write_queue_capacity: 0,
                ..Default::default()
            }),
            Handle::current(),
        )
        .err()
        .expect("write_queue_capacity = 0 must fail");
        assert!(format!("{err:#}").contains("write_queue_capacity"));

        Ok(())
    }

    #[tokio::test]
    async fn clean_shutdown_and_drop_without_thread_leak() -> anyhow::Result<()> {
        // Explicit shutdown(): joins writer thread, is idempotent, and fails
        // subsequent writes cleanly without hanging.
        let dir1 = tempfile::tempdir()?;
        let path_label1 = format!("{}", dir1.path().display());
        let spool1 = RocksSpool::new(dir1.path(), false, None, Handle::current())?;
        let id = SpoolId::new();
        spool1
            .store(id, test_payload(b"before-shutdown"), false, None)
            .await?;

        spool1.shutdown().await?;
        assert!(spool1.writer.lifecycle.lock().join_handle.is_none());
        // Second shutdown is a clean no-op.
        spool1.shutdown().await?;

        let err = spool1
            .store(SpoolId::new(), test_payload(b"after-shutdown"), false, None)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("shutting down"));
        let err = spool1.remove(id).await.unwrap_err();
        assert!(format!("{err:#}").contains("shutting down"));

        let depth = WRITE_QUEUE_DEPTH
            .get_metric_with_label_values(&[path_label1.as_str()])
            .unwrap();
        assert_equal!(depth.get(), 0);
        drop(spool1);
        drop(dir1);

        // Implicit Drop without calling shutdown(): joins writer thread cleanly
        // before TempDir cleanup.
        let dir2 = tempfile::tempdir()?;
        let spool2 = RocksSpool::new(dir2.path(), false, None, Handle::current())?;
        spool2
            .store(SpoolId::new(), test_payload(b"drop-only"), false, None)
            .await?;
        drop(spool2);
        dir2.close()?;

        // Pending ops are failed cleanly when drain_on_shutdown runs.
        let dir3 = tempfile::tempdir()?;
        let (mut writer, tx, _shutdown_tx, _db) =
            make_test_writer_loop(dir3.path(), 512 * 1024, 64, 16)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(WriteOp {
            kind: WriteKind::Put {
                id: SpoolId::new(),
                data: test_payload(b"queued-at-shutdown"),
            },
            force_sync: false,
            effective_deadline: Instant::now().saturating_add(Duration::from_secs(30)),
            caller_wins: false,
            reply: reply_tx,
        })?;
        writer.drain_on_shutdown();
        let err = reply_rx.await?.unwrap_err();
        assert!(format!("{err:#}").contains("shutting down"));

        Ok(())
    }
}

/// The rocksdb type doesn't impl Debug, so we get to do it
#[allow(unused)]
#[derive(Debug)]
struct Stats {
    pub mem_table_total: u64,
    pub mem_table_unflushed: u64,
    pub mem_table_readers_total: u64,
    pub cache_total: u64,
}

impl Stats {
    fn total(&self) -> isize {
        (self.mem_table_total + self.mem_table_readers_total + self.cache_total) as isize
    }
}

impl From<rocksdb::perf::MemoryUsageStats> for Stats {
    fn from(s: rocksdb::perf::MemoryUsageStats) -> Self {
        Self {
            mem_table_total: s.mem_table_total,
            mem_table_unflushed: s.mem_table_unflushed,
            mem_table_readers_total: s.mem_table_readers_total,
            cache_total: s.cache_total,
        }
    }
}

/// Read an integer-valued rocksdb property, returning 0 if the property
/// is missing or cannot be parsed.  Used for hot-path checks and metrics
/// gathering; callers that want to distinguish "missing" from "zero"
/// should call `property_int_value` directly.
fn property_u64(db: &DB, name: &rocksdb::properties::PropName) -> u64 {
    db.property_int_value(name).ok().flatten().unwrap_or(0)
}

/// Returns true for errors that require an immediate write pause to protect
/// stored data from further damage.
fn is_definitively_bad(err: &rocksdb::Error) -> bool {
    matches!(err.kind(), ErrorKind::Corruption | ErrorKind::IOError)
}

/// Records a RocksDB error and pauses writes immediately for Corruption
/// and IOError. Logs the first error after startup or a retry, and any
/// error that changes the spool from accepting writes to refusing them.
fn record_foreground_error(health: &Health, path: &Path, err: &rocksdb::Error) {
    let fatal = is_definitively_bad(err);
    if health.record_foreground_error(fatal) {
        if fatal {
            tracing::error!(
                "rocksdb at {}: a store, load, or enumeration hit a {:?} error: {}. \
                 This usually means a missing or corrupt SST file. The load-shedding gate is \
                 latching immediately: ingress will reject traffic and this spool will not accept \
                 further writes until an operator investigates the RocksDB LOG file in the spool \
                 directory, repairs or restores the affected files, and either waits for automatic \
                 recovery (if allow_error_unlatch is enabled) or restarts the process.",
                path.display(),
                err.kind(),
                err.as_ref(),
            );
        } else {
            tracing::error!(
                "rocksdb at {}: a store, load, or enumeration returned an error: {}. This is the \
                 first sign of trouble in a new incident; it does not by itself mean the spool has \
                 stopped accepting writes yet, but the load-shedding gate will close {:?} from \
                 now, at which point ingress will start rejecting traffic -- this happens even if \
                 no further errors occur. Check the RocksDB LOG file in the spool directory for \
                 the underlying cause.",
                path.display(),
                err.as_ref(),
                health.latch_duration(),
            );
        }
    }
}

declare_metric! {
/// Approximate memory usage (bytes) of all the mem-tables.
///
/// This may be useful when understanding the memory usage of
/// the system.
static MEM_TABLE_TOTAL: IntGaugeVec(
        "rocks_spool_mem_table_total",
        &["path"]
    );
}

declare_metric! {
/// Approximate memory usage (bytes) of un-flushed mem-tables.
///
/// This may be useful when understanding the memory usage of
/// the system.
static MEM_TABLE_UNFLUSHED: IntGaugeVec(
        "rocks_spool_mem_table_unflushed",
        &["path"]
    );
}

declare_metric! {
/// Approximate memory usage (bytes) of all the table readers.
///
/// This may be useful when understanding the memory usage of
/// the system.
static MEM_TABLE_READERS_TOTAL: IntGaugeVec(
        "rocks_spool_mem_table_readers_total",
        &["path"]
    );
}

declare_metric! {
/// Approximate memory (bytes) usage by cache.
///
/// This may be useful when understanding the memory usage of
/// the system.
static CACHE_TOTAL: IntGaugeVec(
        "rocks_spool_cache_total",
        &["path"]
    );
}

declare_metric! {
/// Accumulated count of background errors encountered by the rocksdb
/// instance (failed flushes or compactions, typically caused by I/O
/// errors such as missing or corrupt SST files, ENOSPC, or permission
/// problems).
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// This counter is **monotonic** for the lifetime of the process: it
/// does not decrease when rocksdb auto-resumes from transient errors
/// such as a brief ENOSPC.  A non-zero value therefore does not
/// necessarily mean the database is currently wedged; it means at
/// least one background error has occurred since the process started.
///
/// For SRE monitoring, alert on the **rate of change** (e.g.
/// `increase(rocks_spool_background_errors[5m]) > 0`) to catch new
/// occurrences.  For the actionable "the database is wedged right
/// now and we are shedding load" signal, page on
/// `rocks_spool_load_shed_active` instead, which combines this
/// counter, foreground read/write errors, and rocksdb error
/// severity into a single latched indicator.
static BACKGROUND_ERRORS_METRIC: IntGaugeVec(
        "rocks_spool_background_errors",
        &["path"]
    );
}

declare_metric! {
/// Set to 1 when the rocksdb instance is currently refusing writes
/// at the WriteController layer (memtable count or L0 file count
/// reached the stop threshold), 0 otherwise.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// This reflects rocksdb's own `is-write-stopped` property and
/// indicates backpressure rather than a fatal background error.
/// Healthy databases under bursty load may briefly report 1 here.
/// For the "the database is wedged due to a background error"
/// signal, see `rocks_spool_load_shed_active` instead.
static WRITE_STOPPED: IntGaugeVec(
        "rocks_spool_write_stopped",
        &["path"]
    );
}

declare_metric! {
/// Set to 1 while this spool refuses writes, or 0 otherwise. When set,
/// SMTP and HTTP ingress reject traffic, and store/remove operations
/// return an error immediately.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// A foreground operation returning `Corruption` or `IOError` immediately
/// latches the gate, causing subsequent writes to return errors. These failures
/// include missing and corrupt SST files.
///
/// Newly observed background errors, other foreground errors, and timeouts
/// while waiting for RocksDB to accept a write start the `error_latch_duration`
/// delay (default 15 seconds). Even an isolated error causes a latch after
/// this delay.
///
/// With `allow_error_unlatch = true` (the default), writes resume after
/// `error_unlatch_duration` (default 5 minutes) has elapsed since the later
/// of the latch time and the most recent error observation. If the database
/// remains damaged, another error can latch the gate again. Set
/// `allow_error_unlatch = false` to keep writes paused until an operator
/// inspects the database and restarts the process.
///
/// The monitor checks background-error growth and applies the latch and
/// retry timers, then sleeps for 5 seconds. Later errors are handled by
/// the next iteration.
///
/// Automatic retries accept this sampling delay: writes may resume between a
/// background error and its observation. Disable `allow_error_unlatch` to
/// keep writes paused across that window.
///
/// If writes remain paused, inspect `rocks_spool_background_errors` and the
/// RocksDB LOG to identify the storage failure.
static LOAD_SHED_ACTIVE: IntGaugeVec(
        "rocks_spool_load_shed_active",
        &["path"]
    );
}

declare_metric! {
/// Number of background compactions currently running for this
/// rocksdb instance.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// In a healthy, actively-written spool this is typically non-zero
/// in bursts.  A value persistently stuck at 0 while
/// `rocks_spool_compaction_pending` or
/// `rocks_spool_estimate_pending_compaction_bytes` is growing is a
/// strong indicator that the background worker is wedged --
/// cross-reference `rocks_spool_write_stopped` and
/// `rocks_spool_background_errors`.
static NUM_RUNNING_COMPACTIONS_METRIC: IntGaugeVec(
        "rocks_spool_num_running_compactions",
        &["path"]
    );
}

declare_metric! {
/// Set to 1 when at least one compaction is pending for this rocksdb
/// instance, 0 otherwise.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// Brief flapping is normal under write load.  A value of 1 that
/// persists alongside `rocks_spool_num_running_compactions == 0` is
/// suspicious and suggests the compaction worker is not making
/// progress.
static COMPACTION_PENDING_METRIC: IntGaugeVec(
        "rocks_spool_compaction_pending",
        &["path"]
    );
}

declare_metric! {
/// Estimated total bytes that compaction needs to rewrite to bring
/// all levels back under their target sizes.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// This is a backlog indicator.  Steady-state values depend heavily
/// on write rate, compression, and the configured compaction style,
/// so absolute thresholds should be derived from each deployment's
/// baseline.  Unbounded growth over a multi-hour window indicates
/// that compaction cannot keep up with the write rate, which
/// eventually leads to write slowdown
/// (`rocks_spool_actual_delayed_write_rate` becomes non-zero) and
/// then to write stop (`rocks_spool_write_stopped` becomes 1).
///
/// Only meaningful for level-style compaction.
static ESTIMATE_PENDING_COMPACTION_BYTES_METRIC: IntGaugeVec(
        "rocks_spool_estimate_pending_compaction_bytes",
        &["path"]
    );
}

declare_metric! {
/// Current delayed write rate (bytes/second) applied by rocksdb to
/// throttle foreground writers.  0 means no slowdown is in effect.
///
/// {{since('2026.09.22-a276d4a8')}}
///
/// A non-zero value means rocksdb is intentionally slowing writers
/// down because compaction or flush is falling behind.  This is the
/// early-warning signal that precedes a full write stop: if this
/// remains non-zero for an extended period, investigate the
/// compaction backlog
/// (`rocks_spool_estimate_pending_compaction_bytes`) and underlying
/// disk throughput before the database transitions to
/// `rocks_spool_write_stopped == 1`.
static ACTUAL_DELAYED_WRITE_RATE_METRIC: IntGaugeVec(
        "rocks_spool_actual_delayed_write_rate",
        &["path"]
    );
}

declare_metric! {
/// Number of operations (`store` and `remove`) coalesced into each
/// RocksDB `WriteBatch` committed by the dedicated writer thread.
///
/// {{since('dev')}}
///
/// Under low traffic most batches contain 1 operation (zero-linger
/// submission).  Under concurrent load, queued operations coalesce up to
/// `write_batch_max_ops` and `write_batch_max_bytes`, keeping `force_sync`
/// batches isolated from non-sync batches.
static WRITE_BATCH_OPS: HistogramVec(
        "rocks_spool_write_batch_ops",
        &["path"],
        vec![1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0],
    );
}

declare_metric! {
/// Number of write operations (`store` and `remove`) currently queued for
/// the dedicated RocksDB writer thread.
///
/// {{since('dev')}}
///
/// Persistent non-zero depth indicates that foreground writes are arriving
/// faster than RocksDB can absorb batches or that RocksDB is applying write
/// backpressure.
static WRITE_QUEUE_DEPTH: IntGaugeVec(
        "rocks_spool_write_queue_depth",
        &["path"]
    );
}

async fn metrics_monitor(db: Weak<DB>, health: Weak<Health>, path: String) {
    let mem_table_total = MEM_TABLE_TOTAL
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let mem_table_unflushed = MEM_TABLE_UNFLUSHED
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let mem_table_readers_total = MEM_TABLE_READERS_TOTAL
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let cache_total = CACHE_TOTAL
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let background_errors = BACKGROUND_ERRORS_METRIC
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let write_stopped = WRITE_STOPPED
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let load_shed_active = LOAD_SHED_ACTIVE
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let num_running_compactions = NUM_RUNNING_COMPACTIONS_METRIC
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let compaction_pending = COMPACTION_PENDING_METRIC
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let estimate_pending_compaction_bytes = ESTIMATE_PENDING_COMPACTION_BYTES_METRIC
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();
    let actual_delayed_write_rate = ACTUAL_DELAYED_WRITE_RATE_METRIC
        .get_metric_with_label_values(&[path.as_str()])
        .unwrap();

    loop {
        match db.upgrade() {
            Some(db) => {
                match get_memory_usage_stats(Some(&[&db]), None) {
                    Ok(stats) => {
                        mem_table_total.set(stats.mem_table_total as i64);
                        mem_table_unflushed.set(stats.mem_table_unflushed as i64);
                        mem_table_readers_total.set(stats.mem_table_readers_total as i64);
                        cache_total.set(stats.cache_total as i64);
                    }
                    Err(err) => {
                        tracing::error!("error getting stats: {err:#}");
                    }
                };

                let bg = property_u64(&db, BACKGROUND_ERRORS);
                let stopped = property_u64(&db, IS_WRITE_STOPPED);
                let compaction_pending_now = property_u64(&db, COMPACTION_PENDING);
                let num_running = property_u64(&db, NUM_RUNNING_COMPACTIONS);
                background_errors.set(bg as i64);
                write_stopped.set(stopped as i64);
                num_running_compactions.set(num_running as i64);
                compaction_pending.set(compaction_pending_now as i64);
                estimate_pending_compaction_bytes
                    .set(property_u64(&db, ESTIMATE_PENDING_COMPACTION_BYTES) as i64);
                actual_delayed_write_rate.set(property_u64(&db, ACTUAL_DELAYED_WRITE_RATE) as i64);

                let Some(health) = health.upgrade() else {
                    return;
                };
                // Apply each background sample independently. New errors
                // observed after reopening start another latch delay.
                health.sample_background_errors(bg);
                load_shed_active.set(if health.is_active() { 1 } else { 0 });
            }
            None => {
                // Dead
                return;
            }
        }
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
    }
}
