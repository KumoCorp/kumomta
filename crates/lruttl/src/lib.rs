use crate::metrics::*;
use dashmap::DashMap;
use kumo_chrono_helper::Instant;
use kumo_prometheus::prometheus::{Histogram, IntCounter, IntGauge};
use kumo_server_memory::subscribe_to_memory_status_changes_async;
pub use linkme;
use parking_lot::Mutex;
pub use pastey as paste;
use scopeguard::defer;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tokio::time::{timeout, timeout_at, Duration};

mod metrics;

static CACHES: LazyLock<Mutex<Vec<Weak<dyn CachePurger + Send + Sync>>>> =
    LazyLock::new(Mutex::default);

struct Inner<K: Clone + Hash + Eq + Debug, V: Clone + Send + Sync + Debug> {
    name: String,
    tick: AtomicUsize,
    capacity: AtomicUsize,
    allow_stale_reads: AtomicBool,
    cache: DashMap<K, Item<V>>,
    lru_samples: AtomicUsize,
    sema_timeout_milliseconds: AtomicUsize,
    lookup_counter: IntCounter,
    evict_counter: IntCounter,
    expire_counter: IntCounter,
    hit_counter: IntCounter,
    miss_counter: IntCounter,
    populate_counter: IntCounter,
    populate_histogram: Histogram,
    insert_counter: IntCounter,
    stale_counter: IntCounter,
    error_counter: IntCounter,
    wait_gauge: IntGauge,
    size_gauge: IntGauge,
}

impl<
        K: Clone + Debug + Send + Sync + Hash + Eq + 'static,
        V: Clone + Debug + Send + Sync + 'static,
    > Inner<K, V>
{
    pub fn clear(&self) -> usize {
        let num_entries = self.cache.len();

        // We don't simply clear all elements here, as any pending
        // items will be trying to wait to coordinate; we need
        // to aggressively close the semaphore and wake them all up
        // before we remove those entries.
        self.cache.retain(|_k, item| {
            if let ItemState::Pending(in_flight) = &item.item {
                // Force everyone to wakeup and error out
                in_flight.sema.close();
            }
            false
        });

        self.size_gauge.set(self.cache.len() as i64);
        num_entries
    }

    /// Evict up to target entries.
    ///
    /// We use a probablistic approach to the LRU, because
    /// it is challenging to safely thread the classic doubly-linked-list
    /// through dashmap.
    ///
    /// target is bounded to half of number of selected samples, in
    /// order to ensure that we don't randomly pick the newest element
    /// from the set when under pressure.
    ///
    /// Redis uses a similar technique for its LRU as described
    /// in <https://redis.io/docs/latest/develop/reference/eviction/#apx-lru>
    /// which suggests that sampling 10 keys at random to them compare
    /// their recency yields a reasonably close approximation to the
    /// 100% precise LRU.
    ///
    /// Since we also support TTLs, we'll just go ahead and remove
    /// any expired keys that show up in the sampled set.
    pub fn evict_some(&self, target: usize) -> usize {
        let now = Instant::now();

        // Approximate (since it could change immediately after reading)
        // cache size
        let cache_size = self.cache.len();
        // How many keys to sample
        let num_samples = self.lru_samples.load(Ordering::Relaxed).min(cache_size);

        // a list of keys which have expired
        let mut expired_keys = vec![];
        // a random selection of up to num_samples (key, tick) tuples
        let mut samples = vec![];

        // Pick some random keys.
        // The rand crate has some helpers for working with iterators,
        // but they appear to copy many elements into an internal buffer
        // in order to make a selection, and we want to avoid directly
        // considering every possible element because some users have
        // very large capacity caches.
        //
        // The approach taken here is to produce a random list of iterator
        // offsets so that we can skim across the iterator in a single
        // pass and pull out a random selection of elements.
        // The sample function provides a randomized list of indices that
        // we can use for this; we need to sort it first, but the cost
        // should be reasonably low as num_samples should be ~10 or so
        // in the most common configuration.
        {
            let mut rng = rand::thread_rng();
            let mut indices =
                rand::seq::index::sample(&mut rng, cache_size, num_samples).into_vec();
            indices.sort();
            let mut iter = self.cache.iter();
            let mut current_idx = 0;

            /// Advance an iterator by skip_amount.
            /// Ideally we'd use Iterator::advance_by for this, but at the
            /// time of writing that method is nightly only.
            /// Note that it also uses next() internally anyway
            fn advance_by(iter: &mut impl Iterator, skip_amount: usize) {
                for _ in 0..skip_amount {
                    if iter.next().is_none() {
                        return;
                    }
                }
            }

            for idx in indices {
                // idx is the index we want to be on; we'll need to skip ahead
                // by some number of slots based on the current one. skip_amount
                // is that number.
                let skip_amount = idx - current_idx;
                advance_by(&mut iter, skip_amount);

                match iter.next() {
                    Some(map_entry) => {
                        current_idx = idx + 1;
                        let item = map_entry.value();
                        match &item.item {
                            ItemState::Pending(_) | ItemState::Refreshing { .. } => {
                                // Cannot evict a pending lookup
                            }
                            ItemState::Present(_) | ItemState::Failed(_) => {
                                if now >= item.expiration {
                                    expired_keys.push(map_entry.key().clone());
                                } else {
                                    let last_tick = item.last_tick.load(Ordering::Relaxed);
                                    samples.push((map_entry.key().clone(), last_tick));
                                }
                            }
                        }
                    }
                    None => {
                        break;
                    }
                }
            }
        }

        let mut num_removed = 0;
        for key in expired_keys {
            // Sanity check that it is still expired before removing it,
            // because it would be a shame to remove it if another actor
            // has just updated it
            let removed = self
                .cache
                .remove_if(&key, |_k, entry| now >= entry.expiration)
                .is_some();
            if removed {
                tracing::trace!("{} expired {key:?}", self.name);
                num_removed += 1;
                self.expire_counter.inc();
            }
        }

        // Since we're picking random elements, we want to ensure that
        // we never pick the newest element from the set to evict because
        // that is likely the wrong choice. We need enough samples to
        // know that the lowest number we picked is representative
        // of the eldest element in the map overall.
        // We limit ourselves to half of the number of selected samples.
        let target = target.min(samples.len() / 2).max(1);

        // If we met our target, skip the extra work below
        if num_removed >= target {
            self.size_gauge.set(self.cache.len() as i64);
            tracing::trace!("{} expired {num_removed} of target {target}", self.name);
            return num_removed;
        }

        // Sort by ascending tick, which is equivalent to having the
        // LRU within that set towards the front of the vec
        samples.sort_by_key(|(_ka, tick_a)| *tick_a);

        for (key, tick) in samples {
            // Sanity check that the tick value is the same as we expect.
            // If it has changed since we sampled it, then that element
            // is no longer a good candidate for LRU eviction.
            if self
                .cache
                .remove_if(&key, |_k, item| {
                    item.last_tick.load(Ordering::Relaxed) == tick
                })
                .is_some()
            {
                tracing::debug!("{} evicted {key:?}", self.name);
                num_removed += 1;
                self.evict_counter.inc();
                self.size_gauge.set(self.cache.len() as i64);
                if num_removed >= target {
                    return num_removed;
                }
            }
        }

        if num_removed == 0 {
            tracing::debug!(
                "{} did not find anything to evict, target was {target}",
                self.name
            );
        }

        tracing::trace!("{} removed {num_removed} of target {target}", self.name);

        num_removed
    }

    /// Potentially make some progress to get back under
    /// budget on the cache capacity
    pub fn maybe_evict(&self) -> usize {
        let cache_size = self.cache.len();
        let capacity = self.capacity.load(Ordering::Relaxed);
        if cache_size > capacity {
            self.evict_some(cache_size - capacity)
        } else {
            0
        }
    }
}

trait CachePurger {
    fn name(&self) -> &str;
    fn purge(&self) -> usize;
    fn process_expirations(&self) -> usize;
    fn update_capacity(&self, capacity: usize);
}

impl<
        K: Clone + Debug + Send + Sync + Hash + Eq + 'static,
        V: Clone + Debug + Send + Sync + 'static,
    > CachePurger for Inner<K, V>
{
    fn name(&self) -> &str {
        &self.name
    }
    fn purge(&self) -> usize {
        self.clear()
    }
    fn process_expirations(&self) -> usize {
        let now = Instant::now();
        let mut expired_keys = vec![];
        for map_entry in self.cache.iter() {
            let item = map_entry.value();
            match &item.item {
                ItemState::Pending(_) | ItemState::Refreshing { .. } => {
                    // Cannot evict a pending lookup
                }
                ItemState::Present(_) | ItemState::Failed(_) => {
                    if now >= item.expiration {
                        expired_keys.push(map_entry.key().clone());
                    }
                }
            }
        }

        let mut num_removed = 0;
        for key in expired_keys {
            // Sanity check that it is still expired before removing it,
            // because it would be a shame to remove it if another actor
            // has just updated it
            let removed = self
                .cache
                .remove_if(&key, |_k, entry| now >= entry.expiration)
                .is_some();
            if removed {
                num_removed += 1;
                self.expire_counter.inc();
                self.size_gauge.set(self.cache.len() as i64);
            }
        }

        num_removed + self.maybe_evict()
    }

    fn update_capacity(&self, capacity: usize) {
        self.capacity.store(capacity, Ordering::Relaxed);
        // Bring it within capacity.
        // At the time of writing this is a bit half-hearted,
        // but we'll eventually trim down via ongoing process_expirations()
        // calls
        self.process_expirations();
    }
}

fn all_caches() -> Vec<Arc<dyn CachePurger + Send + Sync>> {
    let mut result = vec![];
    let mut caches = CACHES.lock();
    caches.retain(|entry| match entry.upgrade() {
        Some(purger) => {
            result.push(purger);
            true
        }
        None => false,
    });
    result
}

pub fn purge_all_caches() {
    let purgers = all_caches();

    tracing::error!("purging {} caches", purgers.len());
    for purger in purgers {
        let name = purger.name();
        let num_entries = purger.purge();
        tracing::error!("cleared {num_entries} entries from cache {name}");
    }
}

async fn prune_expired_caches() {
    loop {
        tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
        let purgers = all_caches();

        for p in purgers {
            let n = p.process_expirations();
            if n > 0 {
                tracing::debug!("expired {n} entries from cache {}", p.name());
            }
        }
    }
}

#[linkme::distributed_slice]
pub static LRUTTL_VIVIFY: [fn() -> CacheDefinition];

#[macro_export]
macro_rules! optional_doc {
    ($doc:expr) => {
        Some($doc.trim())
    };
    ($($doc:expr)+) => {
        Some(concat!($($doc,)+).trim())
    };
    () => {
        None
    };
}

/// Declare a cache as a static, and link it into the list of possible
/// pre-defined caches.
///
/// Due to a limitation in implementation details, you must also add
/// `linkme.workspace = true` to the manifest of the crate where you
/// use this macro.
#[macro_export]
macro_rules! declare_cache {
    (
     $(#[doc = $doc:expr])*
     $vis:vis
        static $sym:ident:
        LruCacheWithTtl<$key:ty, $value:ty>::new($name:expr, $capacity:expr);
    ) => {
        $(#[doc = $doc])*
        $vis static $sym: ::std::sync::LazyLock<$crate::LruCacheWithTtl<$key, $value>> =
            ::std::sync::LazyLock::new(
                || $crate::LruCacheWithTtl::new($name, $capacity));

        // Link into LRUTTL_VIVIFY
        $crate::paste::paste! {
            #[linkme::distributed_slice($crate::LRUTTL_VIVIFY)]
            static [<VIVIFY_ $sym>]: fn() -> $crate::CacheDefinition = || {
                ::std::sync::LazyLock::force(&$sym);
                $crate::CacheDefinition {
                    name: $name,
                    capacity: $capacity,
                    doc: $crate::optional_doc!($($doc)*),
                }
            };
        }
    };
}

/// Ensure that all caches declared via declare_cache!
/// have been instantiated and returns the set of names.
fn vivify() {
    LazyLock::force(&PREDEFINED_CACHES);
}

fn vivify_impl() -> HashMap<&'static str, CacheDefinition> {
    let mut map = HashMap::new();

    for vivify_func in LRUTTL_VIVIFY {
        let definition = vivify_func();
        assert!(
            !map.contains_key(definition.name),
            "duplicate cache name {}",
            definition.name
        );
        map.insert(definition.name, definition);
    }

    map
}

#[derive(serde::Serialize)]
pub struct CacheDefinition {
    pub name: &'static str,
    pub capacity: usize,
    pub doc: Option<&'static str>,
}

static PREDEFINED_CACHES: LazyLock<HashMap<&'static str, CacheDefinition>> =
    LazyLock::new(vivify_impl);

pub fn get_definitions() -> Vec<&'static CacheDefinition> {
    let mut defs = PREDEFINED_CACHES.values().collect::<Vec<_>>();
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs
}

pub fn is_name_available(name: &str) -> bool {
    !PREDEFINED_CACHES.contains_key(name)
}

/// Update the capacity value for a pre-defined cache
pub fn set_cache_capacity(name: &str, capacity: usize) -> bool {
    if !PREDEFINED_CACHES.contains_key(name) {
        return false;
    }
    let caches = all_caches();
    match caches.iter().find(|p| p.name() == name) {
        Some(p) => {
            p.update_capacity(capacity);
            true
        }
        None => false,
    }
}

pub fn spawn_memory_monitor() {
    vivify();
    tokio::spawn(purge_caches_on_memory_shortage());
    tokio::spawn(prune_expired_caches());
}

async fn purge_caches_on_memory_shortage() {
    tracing::debug!("starting memory monitor");
    let mut memory_status = subscribe_to_memory_status_changes_async().await;
    while let Ok(()) = memory_status.changed().await {
        if kumo_server_memory::get_headroom() == 0 {
            purge_all_caches();

            // Wait a little bit so that we can debounce
            // in the case where we're riding the cusp of
            // the limit and would thrash the caches
            tokio::time::sleep(tokio::time::Duration::from_secs(30)).await;
        }
    }
}

/// The value and the instant it expires, or the error the populate failed
/// with.
type PopulateOutcome<V> = Result<(V, Instant), Arc<anyhow::Error>>;

/// How long a failed populate is cached before a lookup may start another.
/// A failed refresh of an expired entry keeps serving the expired value for
/// this long instead.
const FAILED_POPULATE_TTL: Duration = Duration::from_secs(60);

/// One populate of an entry, shared by the caller running it and the callers
/// waiting on it.
///
/// Waiters take the outcome from here rather than from the map: in a cache
/// that is over capacity, eviction can remove the entry between the populate
/// storing its result and a waiter waking up to read it.
#[derive(Debug)]
struct InFlight<V> {
    /// Single-flight semaphore. The populating caller holds its only permit
    /// and closes it when the populate ends, whether or not it recorded an
    /// outcome.
    sema: Arc<Semaphore>,
    /// Set at most once, before `sema` closes.
    outcome: OnceLock<PopulateOutcome<V>>,
}

impl<V: Clone + Debug> InFlight<V> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sema: Arc::new(Semaphore::new(1)),
            outcome: OnceLock::new(),
        })
    }

    /// Records the outcome of the populate. The caller must hold the permit
    /// of `sema` and must call this only once.
    fn record(&self, outcome: PopulateOutcome<V>) {
        let _ = self.outcome.set(outcome);
    }

    /// Returns whether this populate is currently in progress, as of this
    /// call. The populate may finish, or a new one may start, immediately
    /// after it returns.
    fn is_running(&self) -> bool {
        // `sema` has one permit, and only the owner of this populate keeps it
        // until the populate ends. Any other caller that obtains the permit
        // closes `sema` immediately, which makes this return false.
        !self.sema.is_closed() && self.sema.available_permits() == 0
    }

    /// Returns the recorded outcome as a lookup result, or `None` if the
    /// populate has not recorded one.
    fn lookup(&self) -> Option<Result<ItemLookup<V>, Arc<anyhow::Error>>> {
        self.outcome.get().map(|outcome| match outcome {
            Ok((item, expiration)) => Ok(ItemLookup {
                item: item.clone(),
                expiration: *expiration,
                is_fresh: false,
            }),
            Err(err) => Err(err.clone()),
        })
    }
}

#[derive(Debug, Clone)]
enum ItemState<V>
where
    V: Send,
    V: Sync,
{
    /// The entry's `expiration` is when the value expires.
    Present(V),
    /// The entry's `expiration` is the deadline for the current call to the
    /// populate function. A call still running after it is assumed to be
    /// stuck, and the next caller replaces it.
    Pending(Arc<InFlight<V>>),
    /// The entry's `expiration` is when the cached failure expires.
    Failed(Arc<anyhow::Error>),
    /// The entry's `expiration` is the deadline for the current refresh. A
    /// refresh still running after it is assumed to be stuck, and the next
    /// caller takes it over.
    Refreshing {
        stale_value: V,
        pending: Arc<InFlight<V>>,
    },
}

#[derive(Debug)]
struct Item<V>
where
    V: Send,
    V: Sync,
{
    item: ItemState<V>,
    /// When this entry's current state ends. See `ItemState` for what that
    /// means in each state.
    expiration: Instant,
    last_tick: AtomicUsize,
}

impl<V: Clone + Send + Sync> Clone for Item<V> {
    fn clone(&self) -> Self {
        Self {
            item: self.item.clone(),
            expiration: self.expiration,
            last_tick: self.last_tick.load(Ordering::Relaxed).into(),
        }
    }
}

#[derive(Debug)]
pub struct ItemLookup<V: Debug> {
    /// A copy of the item
    pub item: V,
    /// If true, the get_or_try_insert operation populated the entry;
    /// the operation was a cache miss
    pub is_fresh: bool,
    /// The instant at which this entry will expire
    pub expiration: Instant,
}

pub struct LruCacheWithTtl<K: Clone + Debug + Hash + Eq, V: Clone + Debug + Send + Sync> {
    inner: Arc<Inner<K, V>>,
}

impl<K: Clone + Debug + Hash + Eq, V: Clone + Debug + Send + Sync> Clone for LruCacheWithTtl<K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// The outcome of contending for the right to populate an absent entry.
enum Acquisition<V: Debug> {
    /// Another caller already satisfied the lookup, or it timed out or failed:
    /// the value to hand straight back to the caller.
    Resolved(Result<ItemLookup<V>, Arc<anyhow::Error>>),
    /// This caller won the race and must run the populate.
    Owner {
        /// The single-flight permit of `in_flight`. The owner closes the
        /// semaphore of `in_flight` once it has recorded the outcome and
        /// updated the entry.
        permit: OwnedSemaphorePermit,
        in_flight: Arc<InFlight<V>>,
        /// The expired value and its expiration, present when the entry is
        /// being refreshed with stale reads allowed.
        stale_value: Option<(V, Instant)>,
    },
}

/// How a wait on an [`InFlight`] populate ended.
enum InFlightWait<V: Debug> {
    /// The populate recorded an outcome, or the wait timed out.
    Resolved(Result<ItemLookup<V>, Arc<anyhow::Error>>),
    /// The semaphore closed without an outcome: the populate was cancelled,
    /// panicked, or a cache purge woke its waiters.
    Closed,
    /// The permit was unheld, and this caller now holds it.
    Permit(OwnedSemaphorePermit),
}

/// A detached populate ended without a result reaching the caller: its task
/// exited without recording a result, or a cache purge woke the caller
/// before the task recorded one.
#[derive(Debug)]
pub struct PopulateAbandoned {
    pub cache: String,
    pub key: String,
}

impl std::fmt::Display for PopulateAbandoned {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            fmt,
            "{} populate for {} exited without recording a result",
            self.cache, self.key
        )
    }
}

impl std::error::Error for PopulateAbandoned {}

impl<
        K: Clone + Debug + Hash + Eq + Send + Sync + std::fmt::Debug + 'static,
        V: Clone + Debug + Send + Sync + 'static,
    > LruCacheWithTtl<K, V>
{
    pub fn new<S: Into<String>>(name: S, capacity: usize) -> Self {
        let name = name.into();
        let cache = DashMap::new();

        let lookup_counter = CACHE_LOOKUP
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let hit_counter = CACHE_HIT
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let stale_counter = CACHE_STALE
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let evict_counter = CACHE_EVICT
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let expire_counter = CACHE_EXPIRE
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let miss_counter = CACHE_MISS
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let populate_counter = CACHE_POPULATED
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let populate_histogram = CACHE_POPULATE_DURATION
            .get_metric_with_label_values(&[&name])
            .expect("failed to get histogram");
        let insert_counter = CACHE_INSERT
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let error_counter = CACHE_ERROR
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let wait_gauge = CACHE_WAIT
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");
        let size_gauge = CACHE_SIZE
            .get_metric_with_label_values(&[&name])
            .expect("failed to get counter");

        let inner = Arc::new(Inner {
            name,
            cache,
            tick: AtomicUsize::new(0),
            allow_stale_reads: AtomicBool::new(false),
            capacity: AtomicUsize::new(capacity),
            lru_samples: AtomicUsize::new(10),
            sema_timeout_milliseconds: AtomicUsize::new(120_000),
            lookup_counter,
            evict_counter,
            expire_counter,
            hit_counter,
            miss_counter,
            populate_counter,
            populate_histogram,
            error_counter,
            wait_gauge,
            insert_counter,
            stale_counter,
            size_gauge,
        });

        // Register with the global list of caches using a weak reference.
        // We need to "erase" the K/V types in order to do that, so we
        // use the CachePurger trait for this purpose.
        {
            let generic: Arc<dyn CachePurger + Send + Sync> = inner.clone();
            CACHES.lock().push(Arc::downgrade(&generic));
            tracing::debug!(
                "registered cache {} with capacity {capacity}",
                generic.name()
            );
        }

        Self { inner }
    }

    fn allow_stale_reads(&self) -> bool {
        self.inner.allow_stale_reads.load(Ordering::Relaxed)
    }

    /// Sets whether an expired entry may be served while it is refreshed.
    /// When enabled:
    ///
    /// * The first lookup of an expired entry starts a refresh. Lookups made
    ///   while that refresh is running return the expired value without
    ///   waiting for it.
    /// * A refresh still running after the populate timeout is assumed to be
    ///   stuck, and the next lookup starts a new refresh.
    /// * A failed refresh keeps the expired value for 60 seconds before the
    ///   next refresh is attempted.
    pub fn set_allow_stale_reads(&self, value: bool) {
        self.inner.allow_stale_reads.store(value, Ordering::Relaxed);
    }

    pub fn set_sema_timeout(&self, duration: Duration) {
        self.inner
            .sema_timeout_milliseconds
            .store(duration.as_millis() as usize, Ordering::Relaxed);
    }

    pub fn get_sema_timeout(&self) -> Duration {
        Duration::from_millis(self.inner.sema_timeout_milliseconds.load(Ordering::Relaxed) as u64)
    }

    pub fn clear(&self) -> usize {
        self.inner.clear()
    }

    fn inc_tick(&self) -> usize {
        self.inner.tick.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn update_tick(&self, item: &Item<V>) {
        let v = self.inc_tick();
        item.last_tick.store(v, Ordering::Relaxed);
    }

    pub fn lookup<Q: ?Sized>(&self, name: &Q) -> Option<ItemLookup<V>>
    where
        K: Borrow<Q>,
        Q: Hash + Eq,
    {
        self.inner.lookup_counter.inc();
        match self.inner.cache.get_mut(name) {
            None => {
                self.inner.miss_counter.inc();
                None
            }
            Some(entry) => {
                match &entry.item {
                    ItemState::Present(item) => {
                        let now = Instant::now();
                        if now >= entry.expiration {
                            // Expired
                            if self.allow_stale_reads() {
                                // We don't furnish a result directly, but we
                                // also do not want to remove it from the map
                                // at this stage.
                                // We're assuming that lookup() is called only
                                // via get_or_try_insert when allow_stale_reads
                                // is enabled.
                                self.inner.miss_counter.inc();
                                return None;
                            }

                            // otherwise: remove it from the map.
                            // Take care to drop our ref first so that we don't
                            // self-deadlock
                            drop(entry);
                            if self
                                .inner
                                .cache
                                .remove_if(name, |_k, entry| now >= entry.expiration)
                                .is_some()
                            {
                                self.inner.expire_counter.inc();
                                self.inner.size_gauge.set(self.inner.cache.len() as i64);
                            }
                            self.inner.miss_counter.inc();
                            return None;
                        }
                        self.inner.hit_counter.inc();
                        self.update_tick(&entry);
                        Some(ItemLookup {
                            item: item.clone(),
                            expiration: entry.expiration,
                            is_fresh: false,
                        })
                    }
                    ItemState::Refreshing {
                        stale_value,
                        pending,
                    } if self.allow_stale_reads()
                        && pending.is_running()
                        && Instant::now() < entry.expiration =>
                    {
                        // With stale reads allowed, the cache trades freshness
                        // for latency: rather than wait on the refresh another
                        // caller is already running, return the expired value.
                        self.inner.stale_counter.inc();
                        self.update_tick(&entry);
                        Some(ItemLookup {
                            item: stale_value.clone(),
                            expiration: entry.expiration,
                            is_fresh: false,
                        })
                    }
                    ItemState::Refreshing { .. } | ItemState::Pending(_) | ItemState::Failed(_) => {
                        self.inner.miss_counter.inc();
                        None
                    }
                }
            }
        }
    }

    pub fn get<Q: ?Sized>(&self, name: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq,
    {
        self.lookup(name).map(|lookup| lookup.item)
    }

    pub async fn insert(&self, name: K, item: V, expiration: Instant) -> V {
        self.inner.cache.insert(
            name,
            Item {
                item: ItemState::Present(item.clone()),
                expiration,
                last_tick: self.inc_tick().into(),
            },
        );

        self.inner.insert_counter.inc();
        self.inner.size_gauge.set(self.inner.cache.len() as i64);
        self.inner.maybe_evict();

        item
    }

    /// Returns the current state of the entry for `name`, creating an absent
    /// entry and starting a new populate when the entry is expired or its
    /// current populate is stuck past deadline. `held` is the populate whose
    /// permit the caller holds, if any. That populate is never replaced.
    fn clone_item_state(
        &self,
        name: &K,
        deadline: Instant,
        timeout_duration: Duration,
        held: Option<&Arc<InFlight<V>>>,
    ) -> (ItemState<V>, Instant) {
        let mut is_new = false;
        let mut entry = self.inner.cache.entry(name.clone()).or_insert_with(|| {
            is_new = true;
            Item {
                item: ItemState::Pending(InFlight::new()),
                expiration: deadline,
                last_tick: self.inc_tick().into(),
            }
        });

        // This function assigns a fresh deadline to each populate call it
        // starts. Keeping the entry's old, already-passed expiration would make
        // the new call look stuck to the next caller.
        let now = Instant::now();
        let populate_deadline = now.saturating_add(timeout_duration);
        let past_deadline = now >= entry.expiration;
        let is_held =
            |in_flight: &Arc<InFlight<V>>| held.is_some_and(|held| Arc::ptr_eq(held, in_flight));
        match &entry.value().item {
            ItemState::Pending(in_flight)
            | ItemState::Refreshing {
                pending: in_flight, ..
            } if past_deadline && !in_flight.sema.is_closed() && is_held(in_flight) => {
                // The caller holds this populate's permit and is about to run
                // it, which makes now the start of its deadline. If we treated
                // it as stuck anyway, the caller would give up its permit and
                // start a new populate with that same instant as its deadline;
                // with a zero timeout_duration the new populate would look
                // stuck again immediately, repeating forever.
                entry.value_mut().expiration = populate_deadline;
            }
            ItemState::Pending(in_flight) => {
                if in_flight.sema.is_closed() {
                    entry.value_mut().item = ItemState::Pending(InFlight::new());
                    entry.value_mut().expiration = populate_deadline;
                } else if past_deadline {
                    // Exceeded deadline without closing the semaphore.
                    // Perhaps there is some blocking issue preventing progress?
                    // Force it into an error state to help unclog the rest of
                    // the system
                    tracing::warn!(
                        "{} semaphore for {name:?} remains open, \
                        but the lookup state has not been satisfied within the \
                        populate deadline. Assuming that something is stuck and \
                        making the now-active caller responsible for populating \
                        this entry",
                        self.inner.name
                    );
                    entry.value_mut().item = ItemState::Pending(InFlight::new());
                    entry.value_mut().expiration = populate_deadline;
                }
            }
            ItemState::Refreshing {
                stale_value,
                pending,
            } => {
                // A refresh still running past its deadline is replaced.
                // Otherwise a hung refresh would serve the expired value
                // indefinitely and never try to refresh it again.
                let stuck = !pending.sema.is_closed() && past_deadline;
                if stuck {
                    tracing::warn!(
                        "{} refresh for {name:?} has not completed within the \
                        populate deadline. Assuming that it is stuck and making \
                        the now-active caller responsible for refreshing this entry",
                        self.inner.name
                    );
                }
                if stuck || pending.sema.is_closed() {
                    entry.value_mut().item = ItemState::Refreshing {
                        stale_value: stale_value.clone(),
                        pending: InFlight::new(),
                    };
                    entry.value_mut().expiration = populate_deadline;
                }
            }
            ItemState::Present(item) => {
                if past_deadline {
                    // Expired; we will need to fetch it
                    let pending = InFlight::new();
                    if self.allow_stale_reads() {
                        entry.value_mut().item = ItemState::Refreshing {
                            stale_value: item.clone(),
                            pending,
                        };
                    } else {
                        entry.value_mut().item = ItemState::Pending(pending);
                    }
                    entry.value_mut().expiration = populate_deadline;
                }
            }
            ItemState::Failed(_) => {
                if past_deadline {
                    // Expired; we will need to fetch it
                    entry.value_mut().item = ItemState::Pending(InFlight::new());
                    entry.value_mut().expiration = populate_deadline;
                }
            }
        }

        self.update_tick(&entry);
        let item = entry.value();
        let result = (item.item.clone(), entry.expiration);
        drop(entry);

        if is_new {
            self.inner.size_gauge.set(self.inner.cache.len() as i64);
            self.inner.maybe_evict();
        }

        result
    }

    /// Contend for the right to populate `name`, returning either the resolved
    /// lookup (someone else satisfied it, or the wait timed out or failed) or
    /// the single-flight permit this caller must populate under.
    async fn acquire(
        &self,
        name: &K,
        deadline: Instant,
        timeout_duration: Duration,
    ) -> Acquisition<V> {
        // Retry without an attempt cap: the caller's deadline bounds the wait,
        // enforced by the timeout_at in wait_in_flight.
        loop {
            let (stale_value, in_flight) =
                match self.clone_item_state(name, deadline, timeout_duration, None) {
                    (ItemState::Present(item), expiration) => {
                        return Acquisition::Resolved(Ok(ItemLookup {
                            item,
                            expiration,
                            is_fresh: false,
                        }));
                    }
                    (ItemState::Failed(error), _) => {
                        return Acquisition::Resolved(Err(error));
                    }
                    (
                        ItemState::Refreshing {
                            stale_value,
                            pending,
                        },
                        expiration,
                    ) => (Some((stale_value, expiration)), pending),
                    (ItemState::Pending(in_flight), _) => (None, in_flight),
                };

            let permit = match self
                .wait_in_flight(
                    name,
                    &in_flight,
                    stale_value.as_ref(),
                    deadline,
                    timeout_duration,
                )
                .await
            {
                InFlightWait::Resolved(result) => return Acquisition::Resolved(result),
                InFlightWait::Closed => {
                    self.inner.error_counter.inc();

                    tracing::debug!(
                        "{} lookup for {name:?} woke up semaphores \
                                but no outcome was recorded, \
                                will restart cache lookup",
                        self.inner.name
                    );
                    continue;
                }
                InFlightWait::Permit(permit) => permit,
            };

            // While we slept, someone else may have satisfied
            // the lookup; check it
            let current =
                match self.clone_item_state(name, deadline, timeout_duration, Some(&in_flight)) {
                    (ItemState::Present(item), expiration) => {
                        return Acquisition::Resolved(Ok(ItemLookup {
                            item,
                            expiration,
                            is_fresh: false,
                        }));
                    }
                    (ItemState::Failed(error), _) => {
                        self.inner.hit_counter.inc();
                        return Acquisition::Resolved(Err(error));
                    }
                    (
                        ItemState::Refreshing {
                            stale_value: _,
                            pending,
                        },
                        _,
                    ) => pending,
                    (ItemState::Pending(current), _) => current,
                };

            // The entry may no longer track this in-flight populate: a
            // stuck-entry takeover swaps it for a new one, and this caller
            // must not write its outcome over the replacement.
            if !Arc::ptr_eq(&current, &in_flight) {
                self.inner.error_counter.inc();
                tracing::warn!(
                    "{} mismatched semaphores for {name:?}, \
                            will restart cache resolve.",
                    self.inner.name
                );
                // This permit is for a semaphore no longer referenced by the
                // entry. Close it to release any callers still waiting on it.
                permit.semaphore().close();
                // Restart against the current semaphore of the entry.
                continue;
            }

            return Acquisition::Owner {
                permit,
                in_flight,
                stale_value,
            };
        }
    }

    /// Blocks until the populate tracked by `in_flight` ends or `deadline`
    /// passes. Returns the outcome it recorded, or `Closed` if the populate
    /// ended without recording one. If the deadline passes first, returns a
    /// timeout error. If nothing was holding the permit, returns it.
    ///
    /// With a `stale_value`, this is non-blocking, returning immediately:
    /// it returns `stale_value` as the result instead of waiting for the
    /// populate's outcome.
    async fn wait_in_flight(
        &self,
        name: &K,
        in_flight: &InFlight<V>,
        stale_value: Option<&(V, Instant)>,
        deadline: Instant,
        timeout_duration: Duration,
    ) -> InFlightWait<V> {
        if let Some((item, expiration)) = stale_value {
            return match in_flight.sema.clone().try_acquire_owned() {
                Ok(permit) => InFlightWait::Permit(permit),
                Err(TryAcquireError::NoPermits) => {
                    tracing::debug!(
                        "{} refresh for {name:?} is in progress, \
                        allowing stale value to satisfy the lookup",
                        self.inner.name
                    );
                    self.inner.stale_counter.inc();
                    InFlightWait::Resolved(Ok(ItemLookup {
                        item: item.clone(),
                        expiration: *expiration,
                        is_fresh: false,
                    }))
                }
                Err(TryAcquireError::Closed) => match in_flight.lookup() {
                    Some(result) => InFlightWait::Resolved(result),
                    None => InFlightWait::Closed,
                },
            };
        }

        let acquired = {
            self.inner.wait_gauge.inc();
            defer! {
                self.inner.wait_gauge.dec();
            }
            timeout_at(deadline.into(), in_flight.sema.clone().acquire_owned()).await
        };

        match acquired {
            Ok(Ok(permit)) => InFlightWait::Permit(permit),
            Ok(Err(_closed)) => match in_flight.lookup() {
                Some(result) => InFlightWait::Resolved(result),
                None => InFlightWait::Closed,
            },
            Err(_elapsed) => {
                tracing::debug!(
                    "{} semaphore acquire for {name:?} timed out after \
                        {timeout_duration:?}, returning error",
                    self.inner.name
                );

                self.inner.error_counter.inc();
                InFlightWait::Resolved(Err(Arc::new(anyhow::anyhow!(
                    "{} lookup for {name:?} \
                    timed out after {timeout_duration:?} \
                    on semaphore acquire while waiting for cache to populate",
                    self.inner.name
                ))))
            }
        }
    }

    /// Returns the cached item for `name`, or runs `fut` to produce the item
    /// and insert it, then returns it. `ttl_func` computes the TTL to store
    /// the result under, given the produced value, or a constant for a fixed
    /// TTL.
    ///
    /// Concurrent calls for the same `name` run `fut` at most once: all of them
    /// receive its outcome, success or failure.
    pub async fn get_or_try_insert<E: Into<anyhow::Error>, TTL: FnOnce(&V) -> Duration>(
        &self,
        name: &K,
        ttl_func: TTL,
        fut: impl Future<Output = Result<V, E>>,
    ) -> Result<ItemLookup<V>, Arc<anyhow::Error>> {
        // Fast path avoids cloning the key
        if let Some(entry) = self.lookup(name) {
            return Ok(entry);
        }

        let timeout_duration = Duration::from_millis(
            self.inner.sema_timeout_milliseconds.load(Ordering::Relaxed) as u64,
        );
        let deadline = Instant::now().saturating_add(timeout_duration);

        let (permit, in_flight, stale_value) =
            match self.acquire(name, deadline, timeout_duration).await {
                Acquisition::Resolved(result) => return result,
                Acquisition::Owner {
                    permit,
                    in_flight,
                    stale_value,
                } => (permit, in_flight, stale_value),
            };

        // defer! closes the semaphore when this function returns by any path,
        // including a cancellation while fut is still running.
        defer! {
            permit.semaphore().close();
        }

        self.inner.populate_counter.inc();
        let populate_timer = self.inner.populate_histogram.start_timer();
        let future_result = fut.await.map_err(|err| Arc::new(err.into()));
        populate_timer.observe_duration();

        let succeeded = future_result.is_ok();
        if future_result.is_err() && stale_value.is_some() {
            self.inner.stale_counter.inc();
        }
        let (state, expiration, outcome) = self.settle_populate(
            name,
            future_result,
            ttl_func,
            stale_value.map(|(item, _)| item),
        );
        in_flight.record(outcome.clone());
        // This store must complete before the deferred close above runs.
        self.store_settled(name, &in_flight, state, expiration, succeeded);
        self.inner.maybe_evict();
        outcome.map(|(item, expiration)| ItemLookup {
            item,
            expiration,
            is_fresh: succeeded,
        })
    }

    /// Writes `state` into the entry for `name`, unless the entry has been
    /// removed or another populate has already written its result there.
    /// `succeeded` says whether the populate produced a value. If two
    /// populates for the same entry both finish, the first call wins and the
    /// second is a no-op.
    fn store_settled(
        &self,
        name: &K,
        in_flight: &Arc<InFlight<V>>,
        state: ItemState<V>,
        expiration: Instant,
        succeeded: bool,
    ) {
        let Some(mut entry) = self.inner.cache.get_mut(name) else {
            return;
        };
        let store = match &entry.item {
            // A stuck-entry swap in clone_item_state can leave the entry
            // tracking a newer populate while this one is still running. A
            // value this one produced is stored regardless: discarding it
            // would mean a populate that always outlasts its deadline is
            // never cached. A failure is left for the newer populate to
            // settle.
            ItemState::Pending(current)
            | ItemState::Refreshing {
                pending: current, ..
            } => succeeded || Arc::ptr_eq(current, in_flight),
            // Another populate already settled the entry, and its result is
            // kept. Neither result is known to be the better one, and keeping
            // the first means a settled value never changes under a reader.
            ItemState::Present(_) | ItemState::Failed(_) => false,
        };
        if store {
            entry.item = state;
            entry.expiration = expiration;
            entry.last_tick = self.inc_tick().into();
        }
    }

    /// Decides what a finished populate leaves behind in the cache.
    /// `stale_value` is the expired value the populate was refreshing, if any.
    /// When the populate failed and `stale_value` is `Some`, the returned
    /// state and outcome hold `stale_value` instead of the error.
    fn settle_populate<TTL: FnOnce(&V) -> Duration>(
        &self,
        name: &K,
        result: Result<V, Arc<anyhow::Error>>,
        ttl_func: TTL,
        stale_value: Option<V>,
    ) -> (ItemState<V>, Instant, PopulateOutcome<V>) {
        let now = Instant::now();
        match result {
            Ok(item) => {
                let expiration = now.saturating_add(ttl_func(&item));
                (
                    ItemState::Present(item.clone()),
                    expiration,
                    Ok((item, expiration)),
                )
            }
            Err(err) => {
                self.inner.error_counter.inc();
                let expiration = now.saturating_add(FAILED_POPULATE_TTL);
                match stale_value {
                    Some(item) => {
                        tracing::warn!(
                            "{} refresh for {name:?} failed, serving the expired \
                            value for another {FAILED_POPULATE_TTL:?}: {err:#}",
                            self.inner.name
                        );
                        (
                            ItemState::Present(item.clone()),
                            expiration,
                            Ok((item, expiration)),
                        )
                    }
                    None => (ItemState::Failed(err.clone()), expiration, Err(err)),
                }
            }
        }
    }

    /// Returns the cached item for `name`, or populates it on a spawned task.
    /// Cancelling this call does not cancel that task, and the entry for `name`
    /// is still populated.
    ///
    /// This call reports `is_fresh` as false.
    ///
    /// With stale reads allowed, a lookup of an expired entry is non-blocking,
    /// returning the expired value immediately while the refresh runs.
    ///
    /// `make_fut` is invoked at most once. If the spawned populate exits
    /// without recording a result, this returns a [`PopulateAbandoned`].
    /// The caller is responsible for retrying.
    pub async fn get_or_try_insert_detached<E, TTL, MK, F>(
        &self,
        name: &K,
        ttl_func: TTL,
        make_fut: MK,
        populate_timeout: Duration,
    ) -> Result<ItemLookup<V>, Arc<anyhow::Error>>
    where
        E: Into<anyhow::Error> + Send + 'static,
        TTL: Send + 'static + FnOnce(&V) -> Duration,
        MK: FnOnce() -> F,
        F: Future<Output = Result<V, E>> + Send + 'static,
    {
        if let Some(entry) = self.lookup(name) {
            return Ok(entry);
        }

        let timeout_duration = Duration::from_millis(
            self.inner.sema_timeout_milliseconds.load(Ordering::Relaxed) as u64,
        );
        let deadline = Instant::now().saturating_add(timeout_duration);

        let (in_flight, stale_value) = {
            let (permit, in_flight, stale_value) =
                match self.acquire(name, deadline, timeout_duration).await {
                    Acquisition::Resolved(result) => return result,
                    Acquisition::Owner {
                        permit,
                        in_flight,
                        stale_value,
                    } => (permit, in_flight, stale_value),
                };

            let this = self.clone();
            let key = name.clone();
            let fut = make_fut();
            // permit moves into the spawned task below. This clone is the only
            // handle left to close the semaphore if the spawn itself fails.
            let sema = permit.semaphore().clone();
            let task_in_flight = in_flight.clone();
            let stale_item = stale_value.as_ref().map(|(item, _)| item.clone());

            // Extend the entry's expiration to populate_timeout. Without this,
            // it keeps the wait deadline of the calling task, which can be
            // shorter.
            self.set_pending_expiration(name, Instant::now().saturating_add(populate_timeout));

            // Explicitly move processing to the `main` runtime to avoid
            // performance-impacting contention with the calling runtime.
            kumo_server_runtime::spawn_on_main("lruttl-populate", async move {
                // defer! closes the semaphore on every exit path, including a
                // panic in the populate, waking any caller blocked on it.
                defer! {
                    permit.semaphore().close();
                }

                this.inner.populate_counter.inc();
                let populate_timer = this.inner.populate_histogram.start_timer();
                let populate_result = match timeout(populate_timeout, fut).await {
                    Ok(result) => result.map_err(|err| Arc::new(err.into())),
                    Err(_) => Err(Arc::new(anyhow::anyhow!(
                        "{} populate for {key:?} timed out after {populate_timeout:?}",
                        this.inner.name
                    ))),
                };
                populate_timer.observe_duration();
                let succeeded = populate_result.is_ok();
                let (state, expiration, outcome) =
                    this.settle_populate(&key, populate_result, ttl_func, stale_item);

                // Record the outcome before the semaphore closes: a waiter
                // unblocked by that close reads it from task_in_flight.
                task_in_flight.record(outcome);
                this.store_settled(&key, &task_in_flight, state, expiration, succeeded);
                this.inner.maybe_evict();
            })
            .map_err(|err| {
                // The lruttl-populate task above never ran. Its defer! block,
                // which would otherwise close this semaphore, never ran
                // either.
                sema.close();
                Arc::new(anyhow::anyhow!(
                    "{} failed to spawn detached populate for {name:?}: {err:#}",
                    self.inner.name
                ))
            })?;

            (in_flight, stale_value)
        };

        // Wait on in_flight rather than re-reading the entry: eviction can
        // remove the entry after the populate task stores the outcome in it.
        let abandoned = match self
            .wait_in_flight(
                name,
                &in_flight,
                stale_value.as_ref(),
                deadline,
                timeout_duration,
            )
            .await
        {
            InFlightWait::Resolved(result) => return result,
            InFlightWait::Closed => None,
            // The populate task released its permit without closing the
            // semaphore, which means the runtime dropped the task before
            // polling it and the populate never ran.
            InFlightWait::Permit(permit) => Some(permit),
        };
        // Reports the abandonment and leaves retrying to the caller.
        if let Some(permit) = abandoned {
            permit.semaphore().close();
        }
        self.inner.error_counter.inc();
        Err(Arc::new(anyhow::Error::new(PopulateAbandoned {
            cache: self.inner.name.clone(),
            key: format!("{name:?}"),
        })))
    }

    /// Push the expiration of the in-flight entry out to `expiration`, but only
    /// while it is still being populated (Pending or Refreshing). A populate
    /// that already finished keeps its own expiration.
    fn set_pending_expiration(&self, name: &K, expiration: Instant) {
        if let Some(mut entry) = self.inner.cache.get_mut(name) {
            if matches!(
                entry.item,
                ItemState::Pending(_) | ItemState::Refreshing { .. }
            ) {
                entry.expiration = expiration;
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use test_log::test; // run with RUST_LOG=lruttl=trace to trace

    #[test(tokio::test)]
    async fn test_capacity() {
        let cache = LruCacheWithTtl::new("test_capacity", 40);

        let expiration = Instant::now()
            .checked_add(Duration::from_secs(60))
            .expect("60s from now is representable");
        for i in 0..100 {
            cache.insert(i, i, expiration).await;
        }

        assert_eq!(cache.inner.cache.len(), 40, "capacity is respected");
    }

    #[test(tokio::test)]
    async fn test_expiration() {
        let cache = LruCacheWithTtl::new("test_expiration", 1);

        tokio::time::pause();
        let expiration = Instant::now()
            .checked_add(Duration::from_secs(1))
            .expect("1s from now is representable");
        cache.insert(0, 0, expiration).await;

        cache.get(&0).expect("still in cache");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(cache.get(&0).is_none(), "evicted due to ttl");
    }

    #[test(tokio::test)]
    async fn test_zero_ttl_requeries() {
        // A zero TTL makes the inserted entry expire at the instant it is stored.
        let cache = LruCacheWithTtl::<u32, u32>::new("test_zero_ttl_requeries", 1);

        let first = cache
            .get_or_try_insert(&0, |_| Duration::ZERO, async { Ok::<_, anyhow::Error>(1) })
            .await
            .unwrap();
        assert_eq!(first.item, 1);
        assert!(first.is_fresh);

        let second = cache
            .get_or_try_insert(&0, |_| Duration::ZERO, async { Ok::<_, anyhow::Error>(2) })
            .await
            .unwrap();
        assert_eq!(second.item, 2, "the zero-ttl entry was not reused");
        assert!(second.is_fresh);
    }

    #[test(tokio::test)]
    async fn test_over_capacity_slow_resolve() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "test_over_capacity_slow_resolve",
            1,
        ));

        let mut foos = vec![];
        for idx in 0..2 {
            let cache = cache.clone();
            foos.push(tokio::spawn(async move {
                eprintln!("spawned task {idx} is running");
                cache
                    .get_or_try_insert(&"foo".to_string(), |_| Duration::from_secs(86400), async {
                        if idx == 0 {
                            eprintln!("foo {idx} getter sleeping");
                            tokio::time::sleep(Duration::from_secs(300)).await;
                        }
                        eprintln!("foo {idx} getter done");
                        Ok::<_, anyhow::Error>(idx)
                    })
                    .await
            }));
        }

        tokio::task::yield_now().await;

        eprintln!("calling again with immediate getter");
        let result = cache
            .get_or_try_insert(&"bar".to_string(), |_| Duration::from_secs(60), async {
                eprintln!("bar immediate getter running");
                Ok::<_, anyhow::Error>(42)
            })
            .await
            .unwrap();

        assert_eq!(result.item, 42);
        assert_eq!(cache.inner.cache.len(), 1);

        eprintln!("aborting first one");
        foos.remove(0).abort();

        eprintln!("try new key");
        let result = cache
            .get_or_try_insert(&"baz".to_string(), |_| Duration::from_secs(60), async {
                eprintln!("baz immediate getter running");
                Ok::<_, anyhow::Error>(32)
            })
            .await
            .unwrap();
        assert_eq!(result.item, 32);
        assert_eq!(cache.inner.cache.len(), 1);

        eprintln!("waiting second one");
        assert_eq!(1, foos.pop().unwrap().await.unwrap().unwrap().item);

        assert_eq!(cache.inner.cache.len(), 1);
    }

    #[test(tokio::test)]
    async fn detached_populate_survives_caller_cancellation() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "detached_survives_cancel",
            16,
        ));
        let key = "k".to_string();
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));

        let caller = {
            let cache = cache.clone();
            let key = key.clone();
            let started = started.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert_detached(
                        &key,
                        |_| Duration::from_secs(86400),
                        move || {
                            let started = started.clone();
                            let gate = gate.clone();
                            let runs = runs.clone();
                            async move {
                                runs.fetch_add(1, Ordering::SeqCst);
                                started.notify_one();
                                gate.notified().await;
                                Ok::<_, anyhow::Error>(42u64)
                            }
                        },
                        Duration::from_secs(300),
                    )
                    .await
            })
        };

        // Wait until the detached populate is actually running, then cancel the
        // triggering caller before it can complete.
        started.notified().await;
        caller.abort();
        // The detached populate must still finish and insert the value.
        gate.notify_one();

        loop {
            if let Some(value) = cache.get(&key) {
                assert_eq!(value, 42);
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test(tokio::test)]
    async fn detached_second_caller_shares_populate() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "detached_shared_populate",
            16,
        ));
        let key = "k".to_string();
        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));

        let make_caller = || {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert_detached(
                        &key,
                        |_| Duration::from_secs(86400),
                        move || {
                            let gate = gate.clone();
                            let runs = runs.clone();
                            async move {
                                runs.fetch_add(1, Ordering::SeqCst);
                                gate.notified().await;
                                Ok::<_, anyhow::Error>(7u64)
                            }
                        },
                        Duration::from_secs(300),
                    )
                    .await
            })
        };

        let first = make_caller();
        let second = make_caller();

        // Wait until populate is running, then release it.
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        gate.notify_one();

        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        assert_eq!(first.item, 7);
        assert_eq!(second.item, 7);
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "the two callers must share one populate"
        );
    }

    /// The result of a detached populate must reach the waiting caller even
    /// when the entry is evicted right after being written.
    #[test(tokio::test)]
    async fn detached_result_survives_eviction_when_over_capacity() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "detached_result_survives_eviction",
            1,
        ));
        let gate_a = Arc::new(Notify::new());
        let gate_b = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));

        let make_caller = |key: &str, gate: Arc<Notify>, value: u64| {
            let cache = cache.clone();
            let key = key.to_string();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert_detached(
                        &key,
                        |_| Duration::from_secs(86400),
                        move || async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            gate.notified().await;
                            Ok::<_, anyhow::Error>(value)
                        },
                        Duration::from_secs(300),
                    )
                    .await
            })
        };

        let a = make_caller("a", gate_a.clone(), 1);
        let b = make_caller("b", gate_b.clone(), 2);

        while runs.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }

        gate_a.notify_one();
        let a = a.await.unwrap();
        gate_b.notify_one();
        let b = b.await.unwrap();

        assert_eq!(a.unwrap().item, 1);
        assert_eq!(b.unwrap().item, 2);
    }

    /// A caller waiting on a populate started by another caller must receive
    /// that result even when eviction removes the entry before the waiter
    /// wakes.
    #[test(tokio::test)]
    async fn waiter_shares_populate_evicted_when_over_capacity() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "waiter_shares_evicted_populate",
            1,
        ));
        let gate_a = Arc::new(Notify::new());
        let gate_b = Arc::new(Notify::new());
        let runs_a = Arc::new(AtomicUsize::new(0));

        // Eviction skips an entry while a populate for it is running. Holding
        // the populate of "b" open leaves "a" as the only entry eviction can
        // pick in this capacity-1 cache once the populate of "a" stores it.
        let b = {
            let cache = cache.clone();
            let gate_b = gate_b.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"b".to_string(), |_| Duration::from_secs(86400), async {
                        gate_b.notified().await;
                        Ok::<_, anyhow::Error>(2u64)
                    })
                    .await
            })
        };
        let owner = {
            let cache = cache.clone();
            let gate_a = gate_a.clone();
            let runs_a = runs_a.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"a".to_string(), |_| Duration::from_secs(86400), async {
                        runs_a.fetch_add(1, Ordering::SeqCst);
                        gate_a.notified().await;
                        Ok::<_, anyhow::Error>(1u64)
                    })
                    .await
            })
        };
        while runs_a.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let cache = cache.clone();
            let runs_a = runs_a.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"a".to_string(), |_| Duration::from_secs(86400), async {
                        runs_a.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, anyhow::Error>(100u64)
                    })
                    .await
            })
        };
        while cache.inner.wait_gauge.get() == 0 {
            tokio::task::yield_now().await;
        }

        gate_a.notify_one();
        assert_eq!(owner.await.unwrap().unwrap().item, 1);
        assert_eq!(waiter.await.unwrap().unwrap().item, 1);
        assert_eq!(runs_a.load(Ordering::SeqCst), 1);

        gate_b.notify_one();
        assert_eq!(b.await.unwrap().unwrap().item, 2);
    }

    /// A failed populate is shared with its waiters like a successful one,
    /// even when eviction removes the Failed entry before a waiter wakes.
    #[test(tokio::test)]
    async fn waiter_shares_failed_populate_evicted_when_over_capacity() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "waiter_shares_failed_populate",
            1,
        ));
        let gate_a = Arc::new(Notify::new());
        let gate_b = Arc::new(Notify::new());
        let runs_a = Arc::new(AtomicUsize::new(0));

        // Eviction skips an entry while a populate for it is running. Holding
        // the populate of "b" open leaves "a" as the only entry eviction can
        // pick in this capacity-1 cache once the populate of "a" stores it.
        let b = {
            let cache = cache.clone();
            let gate_b = gate_b.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"b".to_string(), |_| Duration::from_secs(86400), async {
                        gate_b.notified().await;
                        Ok::<_, anyhow::Error>(2u64)
                    })
                    .await
            })
        };
        let owner = {
            let cache = cache.clone();
            let gate_a = gate_a.clone();
            let runs_a = runs_a.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"a".to_string(), |_| Duration::from_secs(86400), async {
                        runs_a.fetch_add(1, Ordering::SeqCst);
                        gate_a.notified().await;
                        Err::<u64, _>(anyhow::anyhow!("populate failed"))
                    })
                    .await
            })
        };
        while runs_a.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let cache = cache.clone();
            let runs_a = runs_a.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&"a".to_string(), |_| Duration::from_secs(86400), async {
                        runs_a.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, anyhow::Error>(100u64)
                    })
                    .await
            })
        };
        while cache.inner.wait_gauge.get() == 0 {
            tokio::task::yield_now().await;
        }

        gate_a.notify_one();
        assert_eq!(
            owner.await.unwrap().unwrap_err().to_string(),
            "populate failed"
        );
        assert_eq!(
            waiter.await.unwrap().unwrap_err().to_string(),
            "populate failed"
        );
        assert_eq!(runs_a.load(Ordering::SeqCst), 1);

        gate_b.notify_one();
        assert_eq!(b.await.unwrap().unwrap().item, 2);
    }

    /// Inserts `value` under `key` already expired, as a starting state for
    /// stale-read tests.
    async fn insert_expired(cache: &LruCacheWithTtl<String, u64>, key: &String, value: u64) {
        cache
            .get_or_try_insert(key, |_| Duration::ZERO, async move {
                Ok::<_, anyhow::Error>(value)
            })
            .await
            .unwrap();
    }

    /// Blocks until a populate finishes for `key`: its entry holds a value or a
    /// failure.
    async fn wait_until_settled(cache: &LruCacheWithTtl<String, u64>, key: &String) {
        loop {
            let settled = cache.inner.cache.get(key).is_some_and(|entry| {
                matches!(entry.item, ItemState::Present(_) | ItemState::Failed(_))
            });
            if settled {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// With stale reads allowed, a caller that arrives while an expired entry
    /// is being refreshed receives the expired value without waiting, and the
    /// refreshed value replaces it once the refresh completes.
    #[test(tokio::test)]
    async fn stale_reads_waiter_receives_stale_value_during_refresh() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_reads_waiter_stale",
            16,
        ));
        cache.set_allow_stale_reads(true);
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let refresher = {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        runs.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok::<_, anyhow::Error>(2u64)
                    })
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let stale = timeout(
            Duration::from_secs(5),
            cache.get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<_, anyhow::Error>(3u64)
            }),
        )
        .await
        .expect("lookup must not wait for the refresh")
        .unwrap();
        assert_eq!(stale.item, 1);
        assert!(!stale.is_fresh);
        assert_eq!(cache.inner.stale_counter.get(), 1);

        gate.notify_one();
        let refreshed = refresher.await.unwrap().unwrap();
        assert_eq!(refreshed.item, 2);
        assert!(refreshed.is_fresh);
        assert_eq!(cache.get(&key), Some(2));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// With stale reads allowed, a refresh that outlives the populate deadline
    /// is treated as stuck, and the next lookup starts a new refresh rather
    /// than serving the expired value indefinitely.
    #[test(tokio::test)]
    async fn stale_reads_stuck_refresh_is_taken_over() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_reads_stuck_refresh",
            16,
        ));
        cache.set_allow_stale_reads(true);
        cache.set_sema_timeout(Duration::from_millis(50));
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let runs = Arc::new(AtomicUsize::new(0));
        let hung = {
            let cache = cache.clone();
            let key = key.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<()>().await;
                        Ok::<_, anyhow::Error>(2u64)
                    })
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(cache.get(&key), Some(1));

        tokio::time::sleep(Duration::from_millis(100)).await;
        let taken_over = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<_, anyhow::Error>(3u64)
            })
            .await
            .unwrap();
        assert_eq!(taken_over.item, 3);
        assert!(taken_over.is_fresh);
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        hung.abort();
    }

    /// A refresh that outlives the populate deadline is taken over by a new
    /// one, and when the taken-over populate finally finishes its outcome
    /// must not replace the replacement's.
    #[test(tokio::test)]
    async fn stale_reads_taken_over_refresh_cannot_overwrite() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_reads_taken_over_overwrite",
            16,
        ));
        cache.set_allow_stale_reads(true);
        cache.set_sema_timeout(Duration::from_millis(50));
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let release_old = Arc::new(tokio::sync::Notify::new());
        let old_started = Arc::new(AtomicUsize::new(0));
        let hung = {
            let cache = cache.clone();
            let key = key.clone();
            let release_old = release_old.clone();
            let old_started = old_started.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        old_started.fetch_add(1, Ordering::SeqCst);
                        release_old.notified().await;
                        Ok::<_, anyhow::Error>(2u64)
                    })
                    .await
            })
        };
        while old_started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        // Let the populate deadline pass, then run a replacement refresh.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let replacement = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                Ok::<_, anyhow::Error>(3u64)
            })
            .await
            .unwrap();
        assert_eq!(replacement.item, 3);

        release_old.notify_waiters();
        hung.await.unwrap().unwrap();
        assert_eq!(cache.get(&key), Some(3));
    }

    /// Returns the value the cache holds for `key`, or `None` while the entry
    /// is absent, failed, or still being populated.
    fn settled_value(cache: &LruCacheWithTtl<String, u64>, key: &String) -> Option<u64> {
        cache
            .inner
            .cache
            .get(key)
            .and_then(|entry| match &entry.item {
                ItemState::Present(item) => Some(*item),
                _ => None,
            })
    }

    /// Runs a populate that takes longer than the populate deadline and then
    /// yields `slow_result`, while a second caller takes the entry over as
    /// stuck and populates 3. Returns what the cache holds once the slow
    /// populate has finished with the takeover still running, and again once
    /// the takeover has finished.
    async fn slow_populate_taken_over(
        cache: Arc<LruCacheWithTtl<String, u64>>,
        slow_result: Result<u64, &'static str>,
    ) -> (Option<u64>, Option<u64>) {
        use tokio::sync::Notify;

        cache.set_sema_timeout(Duration::from_millis(50));
        let key = "k".to_string();

        let slow = {
            let cache = cache.clone();
            let key = key.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        slow_result.map_err(|err| anyhow::anyhow!(err))
                    })
                    .await
            })
        };

        // Let the populate deadline pass, then start the takeover and hold it
        // on a gate until the slow populate has finished.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let gate = Arc::new(Notify::new());
        let takeover_started = Arc::new(AtomicUsize::new(0));
        let takeover = {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let takeover_started = takeover_started.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        takeover_started.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok::<_, anyhow::Error>(3u64)
                    })
                    .await
            })
        };
        while takeover_started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let _ = slow.await.unwrap();
        let after_slow = settled_value(&cache, &key);

        gate.notify_one();
        assert_eq!(takeover.await.unwrap().unwrap().item, 3);
        (after_slow, settled_value(&cache, &key))
    }

    /// A populate slower than the populate deadline still gets its value
    /// cached when another caller has taken the entry over in the meantime.
    /// Otherwise a populate that is always that slow would never be cached.
    #[test(tokio::test)]
    async fn slow_populate_is_cached_despite_takeover() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "slow_populate_takeover",
            16,
        ));
        assert_eq!(
            slow_populate_taken_over(cache, Ok(2)).await,
            (Some(2), Some(2))
        );
    }

    /// Like `slow_populate_is_cached_despite_takeover`, but the slow populate
    /// refreshes an already-expired entry instead of starting from cold.
    #[test(tokio::test)]
    async fn stale_reads_slow_refresh_is_cached_despite_takeover() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_slow_refresh_takeover",
            16,
        ));
        cache.set_allow_stale_reads(true);
        insert_expired(&cache, &"k".to_string(), 1).await;
        assert_eq!(
            slow_populate_taken_over(cache, Ok(2)).await,
            (Some(2), Some(2))
        );
    }

    /// Verifies that a failed, taken-over populate does not settle the entry,
    /// leaving the later value from the populate that took it over intact.
    #[test(tokio::test)]
    async fn failed_slow_populate_leaves_entry_to_takeover() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "failed_slow_populate_takeover",
            16,
        ));
        assert_eq!(
            slow_populate_taken_over(cache, Err("backend down")).await,
            (None, Some(3))
        );
    }

    /// Like `failed_slow_populate_leaves_entry_to_takeover`, but the entry
    /// starts out `Refreshing` instead of `Pending`: stale reads are enabled
    /// and the failed populate is a refresh of an already-expired entry. The
    /// failure must not settle the entry back to the stale value, which would
    /// overwrite the takeover's result.
    #[test(tokio::test)]
    async fn stale_reads_failed_slow_refresh_leaves_entry_to_takeover() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_failed_slow_refresh_takeover",
            16,
        ));
        cache.set_allow_stale_reads(true);
        insert_expired(&cache, &"k".to_string(), 1).await;
        assert_eq!(
            slow_populate_taken_over(cache, Err("backend down")).await,
            (None, Some(3))
        );
    }

    /// Verifies that a populate's failure does not re-insert its entry after
    /// the entry was removed from the cache while the populate was still
    /// running.
    #[test(tokio::test)]
    async fn failed_populate_does_not_resurrect_removed_entry() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stale_no_resurrect",
            16,
        ));
        let key = "k".to_string();

        let gate = Arc::new(Notify::new());
        let populate = {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async move {
                        gate.notified().await;
                        anyhow::bail!("backend down")
                    })
                    .await
            })
        };
        // Wait until the spawned populate has created the cache entry.
        while cache.inner.cache.get(&key).is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        cache.clear();
        // Let the populate proceed to its failure now that the entry is gone.
        gate.notify_waiters();
        assert!(populate.await.unwrap().is_err());
        assert!(
            cache.inner.cache.get(&key).is_none(),
            "a failed populate must not re-add an entry that was removed while it ran"
        );
    }

    /// A populate deadline that has already passed when the refresh starts
    /// must not make the caller treat its own refresh as stuck.
    #[test(tokio::test)]
    async fn stale_reads_zero_populate_deadline_still_refreshes() {
        let cache = LruCacheWithTtl::<String, u64>::new("stale_reads_zero_deadline", 16);
        cache.set_allow_stale_reads(true);
        cache.set_sema_timeout(Duration::ZERO);
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let refreshed = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                Ok::<_, anyhow::Error>(2u64)
            })
            .await
            .unwrap();
        assert_eq!(refreshed.item, 2);
    }

    /// The cold-miss form of `stale_reads_zero_populate_deadline_still_refreshes`.
    #[test(tokio::test)]
    async fn zero_populate_deadline_still_populates() {
        let cache = LruCacheWithTtl::<String, u64>::new("zero_deadline", 16);
        cache.set_sema_timeout(Duration::ZERO);
        let key = "k".to_string();

        let populated = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                Ok::<_, anyhow::Error>(2u64)
            })
            .await
            .unwrap();
        assert_eq!(populated.item, 2);
    }

    /// With stale reads allowed, a failed refresh keeps the expired value
    /// instead of caching the failure, and another refresh doesn't start until
    /// the failure backoff elapses.
    #[test(tokio::test)]
    async fn stale_reads_failed_refresh_keeps_stale_value() {
        let cache = LruCacheWithTtl::<String, u64>::new("stale_reads_failed_refresh", 16);
        cache.set_allow_stale_reads(true);
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let refreshed = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                anyhow::bail!("backend down");
                #[allow(unreachable_code)]
                Ok::<_, anyhow::Error>(2u64)
            })
            .await
            .unwrap();
        assert_eq!(refreshed.item, 1);
        assert!(!refreshed.is_fresh);

        let runs = AtomicUsize::new(0);
        let next = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<_, anyhow::Error>(3u64)
            })
            .await
            .unwrap();
        assert_eq!(next.item, 1);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// With stale reads allowed, concurrent detached lookups of an expired
    /// entry all return the expired value immediately, and share one refresh
    /// whose value then replaces it.
    #[test(tokio::test)]
    async fn detached_stale_reads_share_one_background_refresh() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "detached_stale_one_refresh",
            16,
        ));
        cache.set_allow_stale_reads(true);
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let mut lookups = vec![];
        for _ in 0..10 {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            lookups.push(tokio::spawn(async move {
                cache
                    .get_or_try_insert_detached(
                        &key,
                        |_| Duration::from_secs(86400),
                        move || async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            gate.notified().await;
                            Ok::<_, anyhow::Error>(2u64)
                        },
                        Duration::from_secs(86400),
                    )
                    .await
            }));
        }
        // With the populate still blocked on the gate, every lookup returns
        // immediately with the stale value instead of waiting for the refresh
        // to finish.
        for lookup in lookups {
            let lookup = timeout(Duration::from_secs(5), lookup)
                .await
                .expect("lookup must not wait for the refresh");
            assert_eq!(lookup.unwrap().unwrap().item, 1);
        }

        gate.notify_one();
        wait_until_settled(&cache, &key).await;
        assert_eq!(cache.get(&key), Some(2));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// With stale reads allowed, a detached refresh that exceeds the populate
    /// timeout keeps the expired value rather than caching a timeout error.
    #[test(tokio::test)]
    async fn detached_stale_reads_refresh_timeout_keeps_stale_value() {
        let cache = LruCacheWithTtl::<String, u64>::new("detached_stale_timeout", 16);
        cache.set_allow_stale_reads(true);
        let key = "k".to_string();
        insert_expired(&cache, &key, 1).await;

        let stale = cache
            .get_or_try_insert_detached(
                &key,
                |_| Duration::from_secs(86400),
                || async {
                    // Never completes. The test relies on populate_timeout
                    // to fire.
                    std::future::pending::<()>().await;
                    Ok::<_, anyhow::Error>(2u64)
                },
                Duration::from_millis(50),
            )
            .await
            .unwrap();
        assert_eq!(stale.item, 1);

        wait_until_settled(&cache, &key).await;
        assert_eq!(cache.inner.error_counter.get(), 1);

        let runs = Arc::new(AtomicUsize::new(0));
        let runs_in_fut = runs.clone();
        let after = cache
            .get_or_try_insert_detached(
                &key,
                |_| Duration::from_secs(86400),
                move || async move {
                    runs_in_fut.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, anyhow::Error>(3u64)
                },
                Duration::from_millis(50),
            )
            .await
            .unwrap();
        assert_eq!(after.item, 1);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// Verifies that a cache purge during a populate wakes its waiters, which
    /// then start a populate of their own rather than waiting on the purged
    /// one.
    #[test(tokio::test)]
    async fn purge_during_populate_restarts_waiter() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "purge_restarts_waiter",
            16,
        ));
        let key = "k".to_string();
        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));

        let owner = {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        runs.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok::<_, anyhow::Error>(1u64)
                    })
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let cache = cache.clone();
            let key = key.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        runs.fetch_add(1, Ordering::SeqCst);
                        Ok::<_, anyhow::Error>(100u64)
                    })
                    .await
            })
        };
        while cache.inner.wait_gauge.get() == 0 {
            tokio::task::yield_now().await;
        }

        cache.clear();
        assert_eq!(waiter.await.unwrap().unwrap().item, 100);
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        gate.notify_one();
        assert_eq!(owner.await.unwrap().unwrap().item, 1);
    }

    /// A cache purge during a detached populate wakes the caller before the
    /// populate records a result. The caller reports this as PopulateAbandoned.
    #[test(tokio::test)]
    async fn purge_during_detached_populate_reports_abandoned() {
        use tokio::sync::Notify;

        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "purge_detached_abandoned",
            16,
        ));
        let key = "k".to_string();
        let gate = Arc::new(Notify::new());
        let runs = Arc::new(AtomicUsize::new(0));

        let caller = {
            let cache = cache.clone();
            let key = key.clone();
            let gate = gate.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert_detached(
                        &key,
                        |_| Duration::from_secs(86400),
                        move || async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            gate.notified().await;
                            Ok::<_, anyhow::Error>(1u64)
                        },
                        Duration::from_secs(300),
                    )
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 || cache.inner.wait_gauge.get() == 0 {
            tokio::task::yield_now().await;
        }

        cache.clear();
        let err = caller.await.unwrap().unwrap_err();
        assert!(
            err.downcast_ref::<PopulateAbandoned>().is_some(),
            "unexpected error: {err:#}"
        );

        gate.notify_one();
    }

    /// When a populate overruns its deadline, the next caller replaces it
    /// and populates the entry itself. A caller already waiting on the
    /// overrunning populate gives up at its own deadline.
    #[test(tokio::test)]
    async fn stuck_populate_is_replaced_and_waiter_times_out() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "stuck_populate_replaced",
            16,
        ));
        cache.set_sema_timeout(Duration::from_millis(100));
        let key = "k".to_string();
        let runs = Arc::new(AtomicUsize::new(0));

        let stuck = {
            let cache = cache.clone();
            let key = key.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<()>().await;
                        Ok::<_, anyhow::Error>(1u64)
                    })
                    .await
            })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let cache = cache.clone();
            let key = key.clone();
            tokio::spawn(async move {
                cache
                    .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                        Ok::<_, anyhow::Error>(100u64)
                    })
                    .await
            })
        };
        while cache.inner.wait_gauge.get() == 0 {
            tokio::task::yield_now().await;
        }

        tokio::time::sleep(Duration::from_millis(150)).await;

        let err = waiter.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("timed out after"),
            "unexpected error: {err}"
        );

        let replacement = cache
            .get_or_try_insert(&key, |_| Duration::from_secs(86400), async {
                Ok::<_, anyhow::Error>(2u64)
            })
            .await
            .unwrap();
        assert_eq!(replacement.item, 2);

        stuck.abort();
    }

    /// Many concurrent callers over more keys than the cache holds each
    /// receive the value for their own key, through both populate paths.
    #[test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
    async fn high_cardinality_lookups_all_resolve() {
        const KEYS: u64 = 64;
        const TASKS: u64 = 32;
        const LOOKUPS: u64 = 200;

        let cache = Arc::new(LruCacheWithTtl::<u64, u64>::new(
            "high_cardinality_lookups",
            4,
        ));

        let mut tasks = vec![];
        for task in 0..TASKS {
            let cache = cache.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..LOOKUPS {
                    let key = (task * 7 + i * 13) % KEYS;
                    let populate = async move {
                        tokio::task::yield_now().await;
                        Ok::<_, anyhow::Error>(key * 10)
                    };
                    let lookup = if task % 2 == 0 {
                        cache
                            .get_or_try_insert(&key, |_| Duration::from_secs(60), populate)
                            .await
                    } else {
                        cache
                            .get_or_try_insert_detached(
                                &key,
                                |_| Duration::from_secs(60),
                                move || populate,
                                Duration::from_secs(60),
                            )
                            .await
                    };
                    match lookup {
                        Ok(lookup) => assert_eq!(lookup.item, key * 10),
                        Err(err) => panic!("task {task} lookup {i} of key {key}: {err:#}"),
                    }
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    }

    #[test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
    async fn stale_reads_concurrent_refreshes_are_single_flight() {
        const KEYS: usize = 4;
        const TASKS: usize = 32;
        const LOOKUPS: usize = 300;

        let cache = Arc::new(LruCacheWithTtl::<usize, u64>::new(
            "stale_reads_single_flight",
            16,
        ));
        cache.set_allow_stale_reads(true);
        let generation: Arc<Vec<AtomicU64>> =
            Arc::new((0..KEYS).map(|_| AtomicU64::new(0)).collect());
        let running: Arc<Vec<AtomicUsize>> =
            Arc::new((0..KEYS).map(|_| AtomicUsize::new(0)).collect());

        let mut tasks = vec![];
        for task in 0..TASKS {
            let cache = cache.clone();
            let generation = generation.clone();
            let running = running.clone();
            tasks.push(tokio::spawn(async move {
                let mut newest_seen = [0u64; KEYS];
                for i in 0..LOOKUPS {
                    let key = (task * 7 + i * 13) % KEYS;
                    let populate = {
                        let generation = generation.clone();
                        let running = running.clone();
                        async move {
                            assert_eq!(
                                running[key].fetch_add(1, Ordering::SeqCst),
                                0,
                                "two populates ran at once for key {key}"
                            );
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            let value = generation[key].fetch_add(1, Ordering::SeqCst) + 1;
                            running[key].fetch_sub(1, Ordering::SeqCst);
                            Ok::<_, anyhow::Error>(value)
                        }
                    };
                    // Chosen shorter than a lookup takes, to make most
                    // lookups hit an expired entry.
                    let ttl = Duration::from_millis(2);
                    let lookup = if task % 2 == 0 {
                        cache.get_or_try_insert(&key, move |_| ttl, populate).await
                    } else {
                        cache
                            .get_or_try_insert_detached(
                                &key,
                                move |_| ttl,
                                move || populate,
                                Duration::from_secs(60),
                            )
                            .await
                    };
                    match lookup {
                        Ok(lookup) => {
                            assert!(
                                lookup.item >= newest_seen[key],
                                "task {task} key {key}: saw {} after {}",
                                lookup.item,
                                newest_seen[key]
                            );
                            newest_seen[key] = lookup.item;
                        }
                        Err(err) => panic!("task {task} lookup {i} of key {key}: {err:#}"),
                    }
                    tokio::time::sleep(Duration::from_micros(200)).await;
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        for key in 0..KEYS {
            assert!(
                generation[key].load(Ordering::SeqCst) > 5,
                "key {key} was refreshed only {} times",
                generation[key].load(Ordering::SeqCst)
            );
        }
    }

    #[test(tokio::test)]
    async fn detached_populate_timeout_yields_one_error() {
        let cache = Arc::new(LruCacheWithTtl::<String, u64>::new(
            "detached_populate_timeout",
            16,
        ));
        let key = "k".to_string();
        let runs = Arc::new(AtomicUsize::new(0));

        let runs_in_fut = runs.clone();
        let result = cache
            .get_or_try_insert_detached(
                &key,
                |_| Duration::from_secs(86400),
                move || {
                    let runs = runs_in_fut.clone();
                    async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        // Never completes. The test relies on
                        // populate_timeout to fire.
                        std::future::pending::<()>().await;
                        Ok::<_, anyhow::Error>(0u64)
                    }
                },
                Duration::from_millis(50),
            )
            .await;

        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("timed out after"),
            "unexpected error: {err}"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "a timed-out populate must leave a Failed entry, not spin up repeated populates"
        );
    }

    #[test(tokio::test)]
    async fn test_overflowing_ttl_is_clamped() {
        let cache = LruCacheWithTtl::<u32, u32>::new("test_overflow_ttl", 16);

        // A ttl too large for the clock is clamped rather than panicking, and
        // the value stays cached.
        let first = cache
            .get_or_try_insert(&0, |_| Duration::MAX, async { Ok::<_, anyhow::Error>(1) })
            .await
            .unwrap();
        assert!(first.is_fresh);

        let second = cache
            .get_or_try_insert(&0, |_| Duration::MAX, async { Ok::<_, anyhow::Error>(2) })
            .await
            .unwrap();
        assert_eq!(second.item, 1, "the clamped entry is still cached");
        assert!(!second.is_fresh);
    }
}
