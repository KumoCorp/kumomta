use crate::http_server::admin_bounce_v1::AdminBounceEntry;
use crate::queue::insert_context::InsertReason;
use crate::queue::manager::QueueManager;
use crate::queue::queue::{Queue, QueueHandle};
use crate::queue::strategy::{QueueStructure, WheelV1Entry, SINGLETON_WHEEL, SINGLETON_WHEEL_V2};
use crate::queue::wait_for_message_batch;
use crate::ready_queue::ReadyQueueManager;
use anyhow::Context;
use kumo_chrono_helper::{DateTime, Instant};
use kumo_prometheus::declare_metric;
use kumo_server_lifecycle::{Activity, ShutdownSubcription, ShuttingDownError};
use kumo_server_runtime::Runtime;
use message::message::MessageList;
use message::Message;
use parking_lot::FairMutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Once};
use std::time::Duration;
use timeq::PopResult;
use tracing::instrument;

const ONE_SECOND: Duration = Duration::from_secs(1);
const ONE_MINUTE: Duration = Duration::from_secs(60);
const ONE_DAY: Duration = Duration::from_secs(86400);
const V1_TICK: Duration = Duration::from_secs(3);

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
                        (queue_config.retry_interval.get() / 20)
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

fn reinsert_ready(msg: Message, queue: &QueueHandle) -> Option<Message> {
    fn remove(q: &FairMutex<HashSet<Message>>, msg: &Message) -> bool {
        q.lock().remove(msg)
    }

    // Verify that the message is still in the queue
    match &queue.queue {
        QueueStructure::SingletonTimerWheel(q) | QueueStructure::SingletonTimerWheelV2(q) => {
            if remove(q, &msg) {
                let now = DateTime::now();
                let due = msg.get_due().unwrap_or(now);
                REINSERT_TARDY.observe(
                    now.signed_duration_since(due)
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        .as_secs_f64(),
                );

                queue.metrics().sub(1);

                Some(msg)
            } else {
                None
            }
        }
        _ => {
            unreachable!("impossible queue strategy");
        }
    }
}

async fn reinsert_batch(messages: Vec<(Message, QueueHandle)>, total_scheduled: usize) {
    struct Entry {
        queue: QueueHandle,
        messages: Vec<Message>,
    }
    let mut by_queue: HashMap<Arc<String>, Entry> = HashMap::new();
    let mut reinserted = 0;

    let messages_only: Vec<Message> = messages.iter().map(|(msg, _q)| msg.clone()).collect();
    wait_for_message_batch(&messages_only).await;
    for (msg, queue) in messages {
        reinserted += 1;
        match reinsert_ready(msg, &queue) {
            Some(msg) => {
                let entry = by_queue.entry(queue.name.clone()).or_insert_with(|| Entry {
                    queue: queue.clone(),
                    messages: vec![],
                });
                entry.messages.push(msg);
            }
            None => {}
        }
    }
    tracing::debug!(
        "singleton_wheel: done reinserting {reinserted}. total scheduled={total_scheduled}"
    );

    for (_queue_name, entry) in by_queue.drain() {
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
}

async fn reinsert_ready_v2(
    msg: Message,
    to_shrink: &mut HashMap<String, QueueHandle>,
) -> anyhow::Result<()> {
    // Note that there is a potential race here that we cannot detect
    // until we try to call the v2 cancel method.
    // If we are no longer responsible for the message (detected later),
    // we might load the metadata here while a concurrent actor is requeing
    // the message and releasing the metadata.
    // That can cause the get_queue_name method to fail.
    // We address this in the v1 flavor of this function by keeping
    // the associate Queue handle so that we don't need to muck with the
    // metadata at all.
    // Here, we don't and can't do that.
    msg.load_meta_if_needed().await?;
    let queue_name = msg.get_queue_name().await.context("msg.get_queue_name")?;
    // Use get_opt rather than resolve here. If the queue is not currently
    // tracked in the QueueManager then this message cannot possibly belong
    // to it. Using resolve would have the side effect of creating an empty
    // queue for it, which will then age out later. It's a waste to do that,
    // so we just check and skip.
    let queue =
        QueueManager::get_opt(&queue_name).ok_or_else(|| anyhow::anyhow!("no scheduled queue"))?;

    fn remove(q: &FairMutex<HashSet<Message>>, msg: &Message) -> bool {
        q.lock().remove(msg)
    }

    // Verify that the message is still in the queue
    match &queue.queue {
        QueueStructure::SingletonTimerWheel(q) | QueueStructure::SingletonTimerWheelV2(q) => {
            if remove(q, &msg) {
                queue.metrics().sub(1);
                let now = DateTime::now();
                let due = msg.get_due().unwrap_or(now);
                REINSERT_TARDY.observe(
                    now.signed_duration_since(due)
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        .as_secs_f64(),
                );
                queue
                    .insert_ready(msg, InsertReason::DueTimeWasReached.into(), None)
                    .await?;
                if !to_shrink.contains_key(queue.name.as_str()) {
                    to_shrink.insert(queue.name.to_string(), queue);
                }
            }
        }
        _ => {
            anyhow::bail!("impossible queue strategy");
        }
    }

    Ok(())
}

async fn reinsert_batch_v2(messages: Vec<Message>, total_scheduled: usize) {
    let mut to_shrink = HashMap::new();
    let mut reinserted = 0;

    wait_for_message_batch(&messages).await;
    for msg in messages {
        reinserted += 1;
        if let Err(err) = reinsert_ready_v2(msg, &mut to_shrink).await {
            tracing::error!("singleton_wheel: reinsert_ready: {err:#}");
        }
    }
    tracing::debug!(
        "singleton_wheel: done reinserting {reinserted}. total scheduled={total_scheduled}"
    );

    for (_queue_name, queue) in to_shrink.drain() {
        queue.queue.shrink();
    }
    to_shrink.shrink_to_fit();
}

async fn process_batch_v2(messages: Vec<Message>, total_scheduled: usize) {
    let now = DateTime::now();
    for msg in &messages {
        let due = msg.get_due().unwrap_or(now);
        POP_TARDY.observe(
            now.signed_duration_since(due)
                .to_std()
                .unwrap_or(Duration::ZERO)
                .as_secs_f64(),
        );
    }

    if let Err(err) = QMAINT_RUNTIME.spawn(
        "reinsert_batch",
        reinsert_batch_v2(messages, total_scheduled),
    ) {
        tracing::error!("run_singleton_wheel_v1: failed to spawn reinsert_batch: {err:#}");
    }
}

declare_metric! {
/// The number of seconds that passes between calls to a singleon timerwheel pop.
///
/// This gives an indication of how heavily loaded the timerwheel buckets might be, but is not
/// generally useful to chart.
static POP_LATENCY: Histogram("timeq_pop_latency");
}

declare_metric! {
/// The time difference between the due and current time for a singleon timerwheel pop.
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
/// The time difference between the due and current time for a singleon timerwheel reinsertion.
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

async fn run_singleton_wheel_v1() -> anyhow::Result<()> {
    let mut shutdown = ShutdownSubcription::get();

    tracing::debug!("singleton_wheel_v1: starting up");

    loop {
        if tokio::time::timeout(V1_TICK, shutdown.shutting_down())
            .await
            .is_ok()
        {
            tracing::info!("singleton_wheel: stopping");
            return Ok(());
        }
        tracing::trace!("singleton_wheel_v1 ticking");
        TOTAL_QMAINT_RUNS.inc();

        fn pop() -> (Vec<WheelV1Entry>, usize) {
            let _timer = POP_LATENCY.start_timer();
            let mut wheel = SINGLETON_WHEEL.lock();

            let msgs = if let PopResult::Items(weak_messages) = wheel.pop() {
                tracing::debug!("singleton_wheel: popped {} messages", weak_messages.len());
                weak_messages
            } else {
                vec![]
            };

            (msgs, wheel.len())
        }

        let (msgs, total_scheduled) = pop();

        let mut messages = vec![];
        let now = DateTime::now();
        for weak_message in msgs {
            if let Some((msg, queue)) = weak_message.upgrade() {
                // Make sure we're using the correct QueueStructure
                let QueueStructure::SingletonTimerWheel(q) = &queue.queue else {
                    unreachable!("impossible queue strategy");
                };

                // Check the Message to see if it's in the scheduled queue.
                let mut due = {
                    let members = q.lock();
                    if !members.contains(&msg) {
                        continue;
                    }
                    msg.get_due().unwrap_or(now)
                };

                // We are checking to see if the time of send between when the Message is due
                // and now is greater than the length of a normal tick. If it is, then we return
                // the Message to the SINGLETON_WHEEL
                let delay = due.signed_duration_since(now).to_std().unwrap_or_default();
                if delay > V1_TICK {
                    let mut wheel = SINGLETON_WHEEL.lock();
                    let members = q.lock();
                    if !members.contains(&msg) {
                        continue;
                    }

                    // Insert the Message into the SINGLETON_WHEEL
                    match wheel.insert(weak_message) {
                        Ok(()) => continue,
                        Err(timeq::TimerError::Expired(_)) => {
                            due = msg.get_due().unwrap_or(now);
                        }
                        Err(timeq::TimerError::NotFound) => unreachable!(),
                    }
                }
                POP_TARDY.observe(
                    now.signed_duration_since(due)
                        .to_std()
                        .unwrap_or(Duration::ZERO)
                        .as_secs_f64(),
                );
                messages.push((msg, queue));
            }
        }
        if messages.is_empty() {
            continue;
        }

        if let Err(err) =
            QMAINT_RUNTIME.spawn("reinsert_batch", reinsert_batch(messages, total_scheduled))
        {
            tracing::error!("run_singleton_wheel_v1: failed to spawn reinsert_batch: {err:#}");
        }
    }
}

async fn run_singleton_wheel_v2() -> anyhow::Result<()> {
    let mut shutdown = ShutdownSubcription::get();

    tracing::debug!("singleton_wheel_v2: starting up");

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = shutdown.shutting_down() => {
                tracing::info!("singleton_wheel: stopping");
                return Ok(());
            }
        }
        tracing::trace!("singleton_wheel_v2 ticking");
        TOTAL_QMAINT_RUNS.inc();

        fn pop() -> (MessageList, usize) {
            let _timer = POP_LATENCY.start_timer();
            let mut wheel = SINGLETON_WHEEL_V2.lock();

            let ready = wheel.pop();
            if !ready.is_empty() {
                tracing::debug!("singleton_wheel_v2: popped {} messages", ready.len());
            }

            (ready, wheel.len())
        }

        let (messages, total_scheduled) = pop();
        process_batch_v2(messages.into_iter().collect(), total_scheduled).await;
    }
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

#[inline]
pub fn start_singleton_wheel_v1() {
    static STARTED_SINGLETON_WHEEL: Once = Once::new();
    STARTED_SINGLETON_WHEEL.call_once(|| {
        start_ticker("wheel_v1", async move {
            if let Err(err) = run_singleton_wheel_v1().await {
                tracing::error!("run_singleton_wheel_v1: {err:#}");
            }
        });
    });
}

#[inline]
pub fn start_singleton_wheel_v2() {
    static STARTED_SINGLETON_WHEEL_V2: Once = Once::new();
    STARTED_SINGLETON_WHEEL_V2.call_once(|| {
        start_ticker("wheel_v2", async move {
            if let Err(err) = run_singleton_wheel_v2().await {
                tracing::error!("run_singleton_wheel_v2: {err:#}");
            }
        });
    });
}
