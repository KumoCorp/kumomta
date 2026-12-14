use crate::http_server::admin_bounce_v1::AdminBounceEntry;
use crate::queue::insert_context::InsertReason;
use crate::queue::manager::QueueManager;
use crate::queue::queue::{Queue, QueueHandle};
use crate::queue::strategy::{
    QueueStrategy, QueueStructure, WheelV1Entry, SINGLETON_WHEEL, SINGLETON_WHEEL_V2,
};
use crate::queue::wait_for_message_batch;
use crate::ready_queue::ReadyQueueManager;
use anyhow::Context;
use kumo_chrono_helper::{DateTime, Instant};
use kumo_prometheus::declare_metric;
use kumo_server_lifecycle::{Activity, ShutdownSubcription, ShuttingDownError};
use kumo_server_runtime::Runtime;
use message::Message;
use parking_lot::FairMutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Once};
use std::time::Duration;
use timeq::{PopResult, TimerError};
use tracing::instrument;

const ONE_SECOND: Duration = Duration::from_secs(1);
const ONE_MINUTE: Duration = Duration::from_secs(60);
const ONE_DAY: Duration = Duration::from_secs(86400);
const SINGLETON_TICK_INTERVAL: Duration = Duration::from_secs(3);

static QMAINT_THREADS: AtomicUsize = AtomicUsize::new(0);
pub static QMAINT_RUNTIME: LazyLock<Runtime> =
    LazyLock::new(|| Runtime::new("qmaint", |cpus| cpus / 4, &QMAINT_THREADS).unwrap());

pub fn set_qmaint_threads(n: usize) {
    QMAINT_THREADS.store(n, Ordering::SeqCst);
}

declare_metric! {
/// Total number of times a scheduled queue maintainer was run.
///
/// This metric is not generally useful to chart.
/// It gives an indication that schedule queue maintainers are
/// ticking over, but it is difficult to reason much beyond that
/// that is happening.
pub static TOTAL_QMAINT_RUNS: IntCounter("total_qmaint_runs");
}

pub async fn queue_meta_maintainer() -> anyhow::Result<()> {
    let activity = Activity::get(format!("Queue Manager Meta Maintainer"))?;
    let mut shutdown = ShutdownSubcription::get();
    shutdown.shutting_down().await;
    tracing::trace!("queue_meta_maintainer: system is shutting down");
    loop {
        // Drop cached failures: during shutdown nothing re-resolves to clear
        // them, and one left in the map would stop this loop from finishing.
        QueueManager::purge_failed();

        if !QueueManager::work_remains() && ReadyQueueManager::number_of_queues() == 0 {
            tracing::debug!("All queues are reaped");
            drop(activity);
            return Ok(());
        }

        tracing::trace!("queue_meta_maintainer: get all scheduled queue names");
        let names = QueueManager::all_queue_names();
        tracing::trace!(
            "queue_meta_maintainer: got {} scheduled queue names",
            names.len()
        );

        for name in names {
            tracing::trace!("queue_meta_maintainer: examine {name}");
            if let Some(queue) = QueueManager::get_opt(&name) {
                tracing::trace!("queue_meta_maintainer: draining {name}");
                for msg in queue.drain_timeq() {
                    Queue::save_if_needed_and_log(&msg, None).await;
                }

                if queue.is_empty() && ReadyQueueManager::number_of_queues() == 0 {
                    if QueueManager::remove_handle_if(&name, &queue, || {
                        queue.is_empty() && ReadyQueueManager::number_of_queues() == 0
                    }) {
                        tracing::debug!("{name}: there are no more queues and the scheduled queue is empty, reaping");
                    }
                }
            }
        }

        tracing::trace!("queue_meta_maintainer: sleep for a second");
        tokio::time::sleep(ONE_SECOND).await;
    }
}

/// Note that this is only spawned for QueueStrategy::TimerWheel
/// or QueueStrategy::SkipList.
/// The SingletonTimerWheel variants do not spawn this.
#[instrument(skip(q))]
pub async fn maintain_named_queue(q: &QueueHandle) -> anyhow::Result<()> {
    let mut shutdown = ShutdownSubcription::get();
    let mut next_item_due = Instant::now();

    loop {
        let sleeping = Instant::now();
        let reason = tokio::select! {
            _ = tokio::time::sleep_until(next_item_due.into()) => {"due"}
            _ = shutdown.shutting_down() => {"shutting_down"}
            _ = q.notify_maintainer.notified() => {"notified"}
        };

        TOTAL_QMAINT_RUNS.inc();

        {
            tracing::debug!(
                "maintaining {} {:?} which has {} entries. wakeup after {:?} reason={reason}",
                q.name,
                q.queue.strategy(),
                q.queue.len(),
                sleeping.saturating_elapsed(),
            );

            if let Some(b) = AdminBounceEntry::get_for_queue_name(&q.name) {
                q.bounce_all(&b).await;
            }

            if q.activity.is_shutting_down() {
                for msg in q.drain_timeq() {
                    Queue::save_if_needed_and_log(&msg, None).await;
                    drop(msg);
                }

                // Bow out and let the queue_meta_maintainer finish up
                return Ok(());
            }

            let (messages, next_due_in) = q.queue.pop();

            let now = Instant::now();

            next_item_due = if q.queue.is_timer_wheel() {
                // For a timer wheel, we need to (fairly consistently) tick it
                // over in order to promote things to the ready queue.
                // We do this based on the retry duration; the product default
                // is a 20m retry duration for which we want to tick once per
                // minute.
                // For shorter intervals we scale this accordingly.
                // To avoid very excessively wakeups for very short or very
                // long intervals, we clamp to between 1s and 1m.

                debug_assert!(
                    next_due_in.is_none(),
                    "next_due_in should never be populated for timerwheel"
                );

                let queue_config = q.queue_config.borrow();
                now.saturating_add(
                    queue_config.timerwheel_tick_interval.unwrap_or(
                        (queue_config.retry_interval / 20)
                            .max(ONE_SECOND)
                            .min(ONE_MINUTE),
                    ),
                )
            } else {
                now.saturating_add(next_due_in.unwrap_or(ONE_DAY))
            };

            if !messages.is_empty() {
                q.metrics().sub(messages.len());
                tracing::debug!("{} {} msgs are now ready", q.name, messages.len());

                wait_for_message_batch(&messages).await;

                for msg in messages {
                    q.insert_ready(msg, InsertReason::DueTimeWasReached.into(), None)
                        .await?;
                }
            }
        }
    }
}

declare_metric! {
/// Time spent acquiring the singleton wheel lock and popping entries.
///
/// This gives an indication of how heavily loaded the timerwheel buckets might be, but is not
/// generally useful to chart.
static POP_LATENCY: Histogram("timeq_pop_latency");
}

declare_metric! {
/// The time difference between the due and current time for a singleton timerwheel pop.
///
/// This gives an indication of whether the scheduled queue
/// maintainer is keeping up with the load.  It is generally
/// acceptable for this value to be a few seconds "late" due
/// to a combination of time wheel bucket granularity and
/// overall scheduling priority.
static POP_TARDY: Histogram(
        "timeq_pop_tardiness",
        vec![0.25, 0.5, 1.0, 2.5, 3.0, 5.0, 10.0, 15.0]
);
}

declare_metric! {
/// The time difference between the due and current time for a singleton timerwheel reinsertion.
///
/// This gives an indication of whether the scheduled queue
/// maintainer is keeping up with the load.  It is generally
/// acceptable for this value to be a few seconds "late" due
/// to a combination of time wheel bucket granularity and
/// overall scheduling priority.
static REINSERT_TARDY: Histogram(
        "timeq_reinsert_tardiness",
        vec![0.25, 0.5, 1.0, 2.5, 3.0, 5.0, 10.0, 15.0, 30.0,
             45.0, 60.0, 90.0, 180.0, 360.0, 720.0]
    );
}

// Describes the type of reinsertion we are going to do.
enum ReinsertBatch {
    V1 {
        messages: Vec<(Message, QueueHandle)>,
        wait_until: Instant,
    },
    V2(Vec<Message>),
}

impl ReinsertBatch {
    fn len(&self) -> usize {
        match self {
            Self::V1 { messages, .. } => messages.len(),
            Self::V2(messages) => messages.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Due to the large similarities between SingletonTimerWheel and
/// SingletonTimerWheelV2, the strategy here is to keep both
/// control flows together as long as possible, until they
/// must diverge into separate flows.
///
/// For purposes of still maintaining uniqueness, the
/// `QueueStrategy` is passed downstream as a marker.
pub fn start_singleton_wheel(strategy: QueueStrategy) {
    static STARTED_V1: Once = Once::new();
    static STARTED_V2: Once = Once::new();

    let (started, label) = match strategy {
        QueueStrategy::SingletonTimerWheel => (&STARTED_V1, "wheel_v1"),
        QueueStrategy::SingletonTimerWheelV2 => (&STARTED_V2, "wheel_v2"),
        _ => unreachable!("impossible queue strategy"),
    };

    // Start the SingletonTimerWheel (either V1 or V2)
    started.call_once(|| {
        start_ticker(label, async move {
            run_singleton_wheel(strategy).await;
        });
    });
}

fn start_ticker(label: &'static str, f: impl std::future::Future<Output = ()> + Send + 'static) {
    std::thread::Builder::new()
        .name(label.into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("failed to build ticker runtime");
            runtime.block_on(f);
        })
        .expect("failed to spawn ticker");
}

async fn run_singleton_wheel(strategy: QueueStrategy) {
    let mut shutdown = ShutdownSubcription::get();

    tracing::debug!("{strategy:?}: starting up");

    loop {
        tokio::select! {
            _ = tokio::time::sleep(SINGLETON_TICK_INTERVAL) => {}
            _ = shutdown.shutting_down() => {
                tracing::info!("{strategy:?}: stopping");
                return;
            }
        }

        tracing::trace!("{strategy:?}: ticking");
        TOTAL_QMAINT_RUNS.inc();
        tick_singleton_wheel(&strategy);
    }
}

fn tick_singleton_wheel(strategy: &QueueStrategy) {
    let (batch, total_scheduled) = prepare_singleton_batch(strategy);

    if batch.is_empty() {
        return;
    }

    if let Err(err) = QMAINT_RUNTIME.spawn("reinsert_batch", reinsert_batch(batch, total_scheduled))
    {
        tracing::error!("{strategy:?}: failed to spawn reinsert_batch: {err:#}");
    }
}

/// This is primarily where separation of implementation occurs.
/// The primary difference between SingletonTimerWheel V1/V2
/// is that V1 upgrades weak messages/queues and V2 consumes popped messages
fn prepare_singleton_batch(strategy: &QueueStrategy) -> (ReinsertBatch, usize) {
    match strategy {
        QueueStrategy::SingletonTimerWheel => {
            let (entries, total_scheduled) = {
                let _timer = POP_LATENCY.start_timer();
                let mut wheel = SINGLETON_WHEEL.lock();
                let entries = match wheel.pop() {
                    PopResult::Items(entries) => entries,
                    PopResult::Sleep(_) | PopResult::Empty => vec![],
                };
                if !entries.is_empty() {
                    tracing::debug!("singleton_wheel: popped {} messages", entries.len());
                }
                (entries, wheel.len())
            };

            let (messages, wait_until) = prepare_messages(
                entries.into_iter().filter_map(|entry| entry.upgrade()),
                |(msg, queue)| (msg, Some(queue)),
                0,
            );
            (
                ReinsertBatch::V1 {
                    messages,
                    wait_until,
                },
                total_scheduled,
            )
        }
        QueueStrategy::SingletonTimerWheelV2 => {
            let (messages, total_scheduled) = {
                let _timer = POP_LATENCY.start_timer();
                let mut wheel = SINGLETON_WHEEL_V2.lock();
                let messages = wheel.pop();
                if !messages.is_empty() {
                    tracing::debug!("singleton_wheel_v2: popped {} messages", messages.len());
                }
                (messages, wheel.len())
            };

            // V2 retains every popped message, so its capacity is known.
            let capacity = messages.len();
            let (messages, _) = prepare_messages(messages, |msg| (msg, None), capacity);
            (ReinsertBatch::V2(messages), total_scheduled)
        }
        _ => unreachable!("impossible queue strategy"),
    }
}

fn prepare_messages<T>(
    entries: impl IntoIterator<Item = T>,
    message_and_queue: impl Fn(&T) -> (&Message, Option<&QueueHandle>),
    capacity: usize,
) -> (Vec<T>, Instant) {
    let started = Instant::now();
    let now = DateTime::now();
    let mut wait = Duration::ZERO;
    let mut messages = Vec::with_capacity(capacity);

    for entry in entries {
        let (msg, queue) = message_and_queue(&entry);
        let due = if let Some(queue) = queue {
            // A V1 rebind may have removed the message or changed its due time.
            let members = v1_members(queue).lock();
            if !members.contains(msg) {
                continue;
            }
            msg.get_due().unwrap_or(now)
        } else {
            msg.get_due().unwrap_or(now)
        };

        if let Some(queue) = queue {
            let delay = due
                .signed_duration_since(now)
                .to_std()
                .unwrap_or(Duration::ZERO);

            if delay > SINGLETON_TICK_INTERVAL {
                if reschedule_v1(msg, queue) {
                    continue;
                }
            } else {
                wait = wait.max(delay);
            }
        }

        POP_TARDY.observe(
            now.signed_duration_since(due)
                .to_std()
                .unwrap_or(Duration::ZERO)
                .as_secs_f64(),
        );
        messages.push(entry);
    }

    (messages, started.saturating_add(wait))
}

async fn reinsert_batch(batch: ReinsertBatch, total_scheduled: usize) {
    let candidates = batch.len();
    match batch {
        ReinsertBatch::V1 {
            messages,
            wait_until,
        } => {
            // A subsequent rebind cannot extend the validated deadline.
            tokio::time::sleep_until(wait_until.into()).await;
            reinsert_messages(messages.into_iter().map(|(msg, queue)| (msg, Some(queue)))).await;
        }
        ReinsertBatch::V2(messages) => {
            wait_for_message_batch(&messages).await;
            reinsert_messages(messages.into_iter().map(|msg| (msg, None))).await;
        }
    }

    tracing::debug!(
        "singleton_wheel: processed {candidates} candidates. scheduled after pop={total_scheduled}"
    );
}

async fn reinsert_messages(messages: impl IntoIterator<Item = (Message, Option<QueueHandle>)>) {
    struct Entry {
        queue: QueueHandle,
        messages: Vec<Message>,
    }

    let mut by_queue: HashMap<Arc<String>, Entry> = HashMap::new();
    let mut to_shrink: HashMap<Arc<String>, QueueHandle> = HashMap::new();

    for (msg, queue) in messages {
        // Only V1 retains a queue handle and dispatches work per queue.
        let dispatch_by_queue = queue.is_some();
        let result: anyhow::Result<()> = async {
            let queue = match queue {
                Some(queue) => queue,
                None => {
                    // V2 has no retained handle. A concurrent requeue may have
                    // released the metadata needed to find the scheduled queue.
                    msg.load_meta_if_needed().await?;
                    let queue_name = msg.get_queue_name().await.context("msg.get_queue_name")?;
                    // If the queue is not tracked, the message cannot belong
                    // to it. Use get_opt rather than resolve to avoid creating
                    // an empty queue that would later need to be reaped.
                    QueueManager::get_opt(&queue_name)
                        .ok_or_else(|| anyhow::anyhow!("no scheduled queue"))?
                }
            };

            if !claim_ready(&msg, &queue).await? {
                return Ok(());
            }

            if dispatch_by_queue {
                let entry = by_queue.entry(queue.name.clone()).or_insert_with(|| Entry {
                    queue: queue.clone(),
                    messages: vec![],
                });
                entry.messages.push(msg);
            } else {
                // Track every successfully claimed queue, including when
                // insert_ready subsequently fails.
                if !to_shrink.contains_key(&queue.name) {
                    to_shrink.insert(queue.name.clone(), queue.clone());
                }
                queue
                    .insert_ready(msg, InsertReason::DueTimeWasReached.into(), None)
                    .await?;
            }

            Ok(())
        }
            .await;

        if dispatch_by_queue {
            result.expect("impossible queue strategy");
        } else if let Err(err) = result {
            tracing::error!("singleton_wheel: reinsert_ready: {err:#}");
        }
    }

    // Dispatch each queue's messages independently.
    for entry in by_queue.into_values() {
        let queue = entry.queue.clone();
        let messages = entry.messages;

        QMAINT_RUNTIME
            .spawn("reinsert", async move {
                for msg in messages {
                    if let Err(err) = queue
                        .insert_ready(msg, InsertReason::DueTimeWasReached.into(), None)
                        .await
                    {
                        if !ShuttingDownError::is_shutting_down(&err) {
                            tracing::error!("Error reinserting message: {err:#}");
                        }
                    }
                }
            })
            .expect("spawn reinsert failed");

        entry.queue.queue.shrink();
    }

    for queue in to_shrink.into_values() {
        queue.queue.shrink();
    }
}

// Claim the message before promoting it so that another maintainer cannot
// also promote the same scheduled entry.
async fn claim_ready(msg: &Message, queue: &QueueHandle) -> anyhow::Result<bool> {
    let (members, recheck_due) = match &queue.queue {
        QueueStructure::SingletonTimerWheel(q) => (q, true),
        QueueStructure::SingletonTimerWheelV2(q) => (q, false),
        _ => anyhow::bail!("impossible queue strategy"),
    };

    loop {
        let observation = {
            let mut members = members.lock();

            if recheck_due {
                // A same-queue rebind can complete after preparation or while
                // the batch sleeps. Validate the due time and remove membership
                // under the same lock so drain cannot interleave with this claim.
                let now = DateTime::now();
                let due = msg.get_due().unwrap_or(now);

                if due > now {
                    None
                } else if members.remove(msg) {
                    Some((now, due))
                } else {
                    return Ok(false);
                }
            } else {
                // V2 does not need to recheck the due time before claiming.
                // Release the membership lock before reading message metadata,
                // preserving the short lock scope of the original V2 path.
                if !members.remove(msg) {
                    return Ok(false);
                }
                drop(members);

                let now = DateTime::now();
                let due = msg.get_due().unwrap_or(now);
                Some((now, due))
            }
        };

        if let Some((now, due)) = observation {
            REINSERT_TARDY.observe(
                now.signed_duration_since(due)
                    .to_std()
                    .unwrap_or(Duration::ZERO)
                    .as_secs_f64(),
            );
            queue.metrics().sub(1);
            return Ok(true);
        }

        // Release the membership lock before acquiring the wheel lock.
        // reschedule_v1 rechecks membership with wheel-before-queue ordering.
        if reschedule_v1(msg, queue) {
            return Ok(false);
        }

        // The timer may expire between our check and insertion (including
        // sub-millisecond rounding). Retry without spinning or claiming a
        // message whose due time is still in the future.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

// Return a message to the timer wheel without changing queue membership.
fn reschedule_v1(msg: &Message, queue: &QueueHandle) -> bool {
    // Preserve the existing wheel-before-queue lock ordering.
    let mut wheel = SINGLETON_WHEEL.lock();
    let members = v1_members(queue).lock();

    // Another operation may have removed the message
    // since we originally inspected it.
    if !members.contains(msg) {
        return true;
    }

    // Insert a new scheduling entry using the current due time.
    match wheel.insert(WheelV1Entry::new(msg, queue)) {
        // Successfully rescheduled.
        Ok(()) => true,

        // The timer wheel considers the message immediately due.
        // The caller must continue processing it.
        Err(TimerError::Expired(_)) => false,

        // Insertion should never produce this error.
        Err(TimerError::NotFound) => unreachable!(),
    }
}

// Retrieve the membership set associated with a V1 queue.
fn v1_members(queue: &QueueHandle) -> &FairMutex<HashSet<Message>> {
    match &queue.queue {
        QueueStructure::SingletonTimerWheel(q) => q,
        _ => unreachable!("impossible queue strategy"),
    }
}
