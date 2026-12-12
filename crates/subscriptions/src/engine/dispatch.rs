//! Volatile, bounded dispatch service. Only the outer engine owns its sender.
use super::EngineCore;
use crate::manager::{GenerationToken, SubscriptionSnapshot, SubscriptionStatusCode};
use crate::{ResourceEvent, SubscriptionConfig};
use futures::FutureExt;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tracing::warn;

type Key = (String, String);
fn key(snapshot: &SubscriptionSnapshot) -> Key {
    (
        snapshot.subscription.tenant_id.clone(),
        snapshot.subscription.id.clone(),
    )
}

/// Effective limits, coherent occupancy, and cumulative overload counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSnapshot {
    pub event_queue_capacity: usize,
    pub event_queue_capacity_per_tenant: usize,
    pub max_pending_notifications: usize,
    pub per_subscription_queue_capacity: usize,
    pub max_pending_notifications_per_tenant: usize,
    pub dispatch_concurrency: usize,
    /// Channel attempts one tenant may hold at once. When it is below
    /// `dispatch_concurrency`, a tenant that already holds a slot also leaves
    /// the last free slot to tenants that hold none.
    pub dispatch_concurrency_per_tenant: usize,
    pub handshake_concurrency: usize,
    /// Activation slots one tenant may hold at once.
    pub handshake_concurrency_per_tenant: usize,
    pub ingress_queued: usize,
    pub evaluating_events: usize,
    pub resident_notifications: usize,
    pub queued_notifications: usize,
    pub active_notifications: usize,
    pub notification_workers: usize,
    pub active_attempts: usize,
    pub pending_activations: usize,
    pub active_activations: usize,
    pub dropped_ingress_full: u64,
    /// Resource events refused because their tenant already held its share
    /// of the ingress queue.
    pub dropped_ingress_tenant_full: u64,
    pub dropped_ingress_closed: u64,
    pub dropped_global_full: u64,
    pub dropped_tenant_full: u64,
    pub dropped_subscription_full: u64,
    pub dropped_worker_full: u64,
    /// Deliveries that panicked. Each also counts as a failed delivery.
    pub panicked_deliveries: u64,
    /// Activation handshakes that panicked. Each sets its Subscription to `error`.
    pub panicked_activations: u64,
}

struct Completion {
    pending: AtomicUsize,
    sender: Mutex<Option<oneshot::Sender<()>>>,
}
pub(super) struct CompletionTicket(Arc<Completion>);
impl CompletionTicket {
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        (
            Self(Arc::new(Completion {
                pending: AtomicUsize::new(1),
                sender: Mutex::new(Some(sender)),
            })),
            receiver,
        )
    }
}
impl Clone for CompletionTicket {
    fn clone(&self) -> Self {
        self.0.pending.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(&self.0))
    }
}
impl Drop for CompletionTicket {
    fn drop(&mut self) {
        if self.0.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(sender) = self
                .0
                .sender
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = sender.send(());
            }
        }
    }
}
struct EventWork {
    event: ResourceEvent,
    completion: Option<CompletionTicket>,
    ingress: IngressGuard,
}
struct IngressGuard {
    state: Weak<SchedulerState>,
    permit: Option<OwnedSemaphorePermit>,
    tenant: String,
}
impl IngressGuard {
    fn begin_evaluation(mut self, state: &Arc<SchedulerState>) -> EvaluationGuard {
        {
            let mut inner = state.lock();
            inner.stats.ingress_queued -= 1;
            inner.release_tenant_ingress(&self.tenant);
            inner.stats.evaluating_events += 1;
        }
        // recv() already returned mpsc capacity. Retain our ingress slot until
        // the queued/evaluating transition is visible as one coherent snapshot.
        self.state = Weak::new();
        self.permit.take();
        EvaluationGuard {
            state: Arc::clone(state),
        }
    }
}
impl Drop for IngressGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut inner = state.lock();
            inner.stats.ingress_queued -= 1;
            inner.release_tenant_ingress(&self.tenant);
        }
    }
}
struct EvaluationGuard {
    state: Arc<SchedulerState>,
}
impl Drop for EvaluationGuard {
    fn drop(&mut self) {
        self.state.lock().stats.evaluating_events -= 1;
    }
}

pub(super) struct ResidentGuard {
    state: Weak<SchedulerState>,
    key: Key,
    generation: GenerationToken,
    active: bool,
}
impl ResidentGuard {
    fn activate(&mut self, inner: &mut Inner) {
        inner.stats.queued_notifications -= 1;
        inner.stats.active_notifications += 1;
        self.active = true;
    }
}
impl Drop for ResidentGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut inner = state.lock();
            inner.stats.resident_notifications -= 1;
            if let Some(count) = inner.tenant_resident.get_mut(&self.key.0) {
                *count -= 1;
                if *count == 0 {
                    inner.tenant_resident.remove(&self.key.0);
                }
            }
            if self.active {
                inner.stats.active_notifications -= 1;
            } else {
                inner.stats.queued_notifications -= 1;
            }
            if let Some(queue) = inner
                .queues
                .get_mut(&self.key)
                .filter(|q| q.generation.same_generation(&self.generation))
            {
                queue.resident -= 1;
                if queue.resident == 0 && !queue.worker {
                    inner.queues.remove(&self.key);
                }
            }
        }
    }
}
struct DeliveryJob {
    snapshot: SubscriptionSnapshot,
    bundle: serde_json::Value,
    /// The resource type of the notification's focus.
    focus_type: String,
    event_number: u64,
    resident: ResidentGuard,
    _completion: Option<CompletionTicket>,
}
struct Queue {
    generation: GenerationToken,
    resident: usize,
    worker: bool,
    pending: VecDeque<DeliveryJob>,
}
struct Activation {
    snapshot: SubscriptionSnapshot,
    running: bool,
    /// Its place among its tenant's pending activations.
    arrival: u64,
    completion: watch::Sender<bool>,
}
impl Drop for Activation {
    fn drop(&mut self) {
        self.completion.send_replace(true);
    }
}
/// The order in which pending work of several tenants gets a slot. Each
/// tenant's items are kept in arrival order, and the tenants that have any take
/// turns.
struct TenantTurns<T> {
    /// Items by arrival. Holds only tenants with a pending item.
    pending: HashMap<String, BTreeMap<u64, T>>,
    /// The tenants in `pending`, next turn first.
    turns: VecDeque<String>,
    /// Slots held per tenant, against the tenant's share.
    running: HashMap<String, usize>,
    next_arrival: u64,
}
/// Pending activations, as Subscription ids. `running` counts against
/// `handshake_concurrency_per_tenant`.
type ActivationOrder = TenantTurns<String>;
impl<T> Default for TenantTurns<T> {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            turns: VecDeque::new(),
            running: HashMap::new(),
            next_arrival: 0,
        }
    }
}
impl TenantTurns<String> {
    /// Adds a pending activation behind its tenant's others.
    fn push(&mut self, key: &Key) -> u64 {
        self.enqueue(&key.0, key.1.clone())
    }
}
impl<T> TenantTurns<T> {
    /// Adds a pending item behind its tenant's others.
    fn enqueue(&mut self, tenant: &str, item: T) -> u64 {
        let arrival = self.next_arrival;
        self.next_arrival += 1;
        let pending = self.pending.entry(tenant.to_string()).or_default();
        if pending.is_empty() {
            self.turns.push_back(tenant.to_string());
        }
        pending.insert(arrival, item);
        arrival
    }
    /// Removes a pending item and returns it. `None` when it is not pending.
    fn remove(&mut self, tenant: &str, arrival: u64) -> Option<T> {
        let pending = self.pending.get_mut(tenant)?;
        let item = pending.remove(&arrival);
        if pending.is_empty() {
            self.pending.remove(tenant);
            self.turns.retain(|t| t != tenant);
        }
        item
    }
    /// Takes the oldest item of the first tenant in turn that runs fewer than
    /// `share`, and counts it as running. A tenant at its share keeps its turn.
    fn start_next(&mut self, share: usize) -> Option<(String, T)> {
        self.start_next_where(|running| running < share)
    }
    /// Takes the oldest item of the first tenant in turn whose running count
    /// is `eligible`, and counts it as running. A tenant that is not eligible
    /// keeps its turn.
    fn start_next_where(&mut self, eligible: impl Fn(usize) -> bool) -> Option<(String, T)> {
        let turn = self
            .turns
            .iter()
            .position(|t| eligible(self.running.get(t).copied().unwrap_or(0)))?;
        let tenant = self.turns.remove(turn)?;
        let pending = self.pending.get_mut(&tenant)?;
        let (_, item) = pending.pop_first()?;
        if pending.is_empty() {
            self.pending.remove(&tenant);
        } else {
            self.turns.push_back(tenant.clone());
        }
        *self.running.entry(tenant.clone()).or_default() += 1;
        Some((tenant, item))
    }
    fn finish(&mut self, tenant: &str) {
        if let Some(count) = self.running.get_mut(tenant) {
            *count -= 1;
            if *count == 0 {
                self.running.remove(tenant);
            }
        }
    }
}
struct Inner {
    stats: DispatchSnapshot,
    queues: HashMap<Key, Queue>,
    /// Resident notifications per tenant, against
    /// `max_pending_notifications_per_tenant`.
    tenant_resident: HashMap<String, usize>,
    attempt_slots: AttemptSlots,
    /// Resource events waiting for evaluation per tenant, against
    /// `event_queue_capacity_per_tenant`.
    tenant_ingress: HashMap<String, usize>,
    activations: HashMap<Key, Activation>,
    /// Orders the entries of `activations` that are not running.
    activation_order: ActivationOrder,
    closed: bool,
}
/// The channel attempt slots and the attempts that wait for one. Tenants with
/// waiting attempts take turns, and each tenant's own get theirs in arrival
/// order.
struct AttemptSlots {
    free: usize,
    /// Slots one tenant may hold at once (`dispatch_concurrency_per_tenant`).
    share: usize,
    /// Free slots left for tenants that hold none (#3634).
    reserve: usize,
    /// Waiting attempts. `running` counts the slots each tenant holds.
    order: TenantTurns<oneshot::Sender<()>>,
}
impl AttemptSlots {
    fn new(concurrency: usize, share: usize) -> Self {
        Self {
            free: concurrency,
            share,
            // A share of every slot asks for no isolation between tenants.
            reserve: usize::from(share < concurrency),
            order: TenantTurns::default(),
        }
    }
    /// Hands the free slots to waiting attempts. A tenant gets a slot while it
    /// holds fewer than `share`, and one that already holds a slot leaves the
    /// last `reserve` free.
    fn grant(&mut self) {
        while self.free > 0 {
            let (free, share, reserve) = (self.free, self.share, self.reserve);
            let Some((_, waiter)) = self
                .order
                .start_next_where(|held| held < share && (held == 0 || free > reserve))
            else {
                break;
            };
            self.free -= 1;
            // A waiter leaves `order` under the state lock before its receiver
            // is dropped, so the receiver of a waiter found here is alive.
            let _ = waiter.send(());
        }
    }
}
impl Inner {
    fn release_tenant_ingress(&mut self, tenant: &str) {
        if let Some(count) = self.tenant_ingress.get_mut(tenant) {
            *count -= 1;
            if *count == 0 {
                self.tenant_ingress.remove(tenant);
            }
        }
    }
    /// Removes an activation, and its place in the order if it was pending.
    fn remove_activation(&mut self, key: &Key) -> Option<Activation> {
        let activation = self.activations.remove(key)?;
        if !activation.running {
            self.stats.pending_activations -= 1;
            self.activation_order.remove(&key.0, activation.arrival);
        }
        Some(activation)
    }
    /// Marks the next pending activation within its tenant's share as running.
    fn start_next_activation(&mut self) -> Option<(Key, SubscriptionSnapshot)> {
        if self.closed {
            return None;
        }
        let key = self
            .activation_order
            .start_next(self.stats.handshake_concurrency_per_tenant)?;
        let Some(activation) = self.activations.get_mut(&key) else {
            self.activation_order.finish(&key.0);
            return None;
        };
        activation.running = true;
        let snapshot = activation.snapshot.clone();
        self.stats.pending_activations -= 1;
        self.stats.active_activations += 1;
        Some((key, snapshot))
    }
}

pub(super) struct SchedulerState {
    inner: Mutex<Inner>,
    shutdown: watch::Sender<bool>,
    activation_wake: Notify,
    ingress_slots: Arc<Semaphore>,
    worker_slots: Arc<Semaphore>,
    activation_slots: Arc<Semaphore>,
}
impl SchedulerState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) fn snapshot(&self) -> DispatchSnapshot {
        self.lock().stats.clone()
    }
    pub(super) async fn closed(&self) {
        let mut receiver = self.shutdown.subscribe();
        while !*receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                break;
            }
        }
    }
    fn close(&self) {
        let (queues, activations) = {
            let mut inner = self.lock();
            inner.closed = true;
            inner.stats.pending_activations = 0;
            inner.activation_order = ActivationOrder::default();
            (
                std::mem::take(&mut inner.queues),
                std::mem::take(&mut inner.activations),
            )
        };
        self.shutdown.send_replace(true);
        self.ingress_slots.close();
        self.worker_slots.close();
        self.activation_slots.close();
        // Job guards acquire the mutex; destroy queues after releasing it.
        drop(queues);
        drop(activations);
        self.activation_wake.notify_one();
    }
    pub(super) fn invalidate_registration(&self, tenant: &str, id: &str) {
        let k = (tenant.to_string(), id.to_string());
        let (queue, activation) = {
            let mut inner = self.lock();
            // Registration/delete has already invalidated its previous token.
            // A delayed caller must not remove a newer live generation by key.
            let queue = if inner
                .queues
                .get(&k)
                .is_some_and(|q| q.generation.is_cancelled())
            {
                inner.queues.remove(&k)
            } else {
                None
            };
            let activation = if inner
                .activations
                .get(&k)
                .is_some_and(|a| a.snapshot.generation.is_cancelled())
            {
                inner.remove_activation(&k)
            } else {
                None
            };
            (queue, activation)
        };
        let removed = queue.is_some() || activation.is_some();
        drop(queue);
        drop(activation);
        if removed {
            self.activation_wake.notify_one();
        }
    }
    pub(super) fn request_activation(
        &self,
        snapshot: SubscriptionSnapshot,
    ) -> watch::Receiver<bool> {
        let k = key(&snapshot);
        let (completion, receiver) = watch::channel(false);
        let removed;
        {
            let mut inner = self.lock();
            if inner.closed || snapshot.generation.is_cancelled() {
                completion.send_replace(true);
                return receiver;
            }
            if let Some(existing) = inner
                .activations
                .get(&k)
                .filter(|a| a.snapshot.generation.same_generation(&snapshot.generation))
            {
                return existing.completion.subscribe();
            }
            removed = inner.remove_activation(&k);
            let arrival = inner.activation_order.push(&k);
            inner.activations.insert(
                k,
                Activation {
                    snapshot,
                    running: false,
                    arrival,
                    completion,
                },
            );
            inner.stats.pending_activations += 1;
        }
        drop(removed);
        self.activation_wake.notify_one();
        receiver
    }
    pub(super) fn reserve(
        self: &Arc<Self>,
        snapshot: &SubscriptionSnapshot,
    ) -> Option<ResidentGuard> {
        let k = key(snapshot);
        loop {
            let mut inner = self.lock();
            if inner.closed || snapshot.generation.is_cancelled() {
                return None;
            }
            // Direct manager registrations also invalidate their token. Retire a
            // cancelled queue before charging the replacement against global capacity.
            if inner
                .queues
                .get(&k)
                .is_some_and(|q| q.generation.is_cancelled())
            {
                let obsolete = inner.queues.remove(&k);
                drop(inner);
                drop(obsolete);
                continue;
            }
            if inner.stats.resident_notifications >= inner.stats.max_pending_notifications {
                inner.stats.dropped_global_full += 1;
                warn!(tenant_id = %k.0, subscription_id = %k.1, "Subscription notification shed: global queue full (drop-new)");
                return None;
            }
            if inner.tenant_resident.get(&k.0).copied().unwrap_or(0)
                >= inner.stats.max_pending_notifications_per_tenant
            {
                inner.stats.dropped_tenant_full += 1;
                warn!(tenant_id = %k.0, subscription_id = %k.1, "Subscription notification shed: tenant share of the queue full (drop-new)");
                return None;
            }
            let capacity = inner.stats.per_subscription_queue_capacity;
            let queue = inner.queues.entry(k.clone()).or_insert_with(|| Queue {
                generation: snapshot.generation.clone(),
                resident: 0,
                worker: false,
                pending: VecDeque::new(),
            });
            if !queue.generation.same_generation(&snapshot.generation) {
                return None;
            }
            if queue.resident >= capacity {
                inner.stats.dropped_subscription_full += 1;
                warn!(tenant_id = %k.0, subscription_id = %k.1, "Subscription notification shed: subscription queue full (drop-new)");
                return None;
            }
            queue.resident += 1;
            *inner.tenant_resident.entry(k.0.clone()).or_default() += 1;
            inner.stats.resident_notifications += 1;
            inner.stats.queued_notifications += 1;
            return Some(ResidentGuard {
                state: Arc::downgrade(self),
                key: k.clone(),
                generation: snapshot.generation.clone(),
                active: false,
            });
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit(
        self: &Arc<Self>,
        core: &Arc<EngineCore>,
        snapshot: SubscriptionSnapshot,
        bundle: serde_json::Value,
        focus_type: String,
        event_number: u64,
        resident: ResidentGuard,
        completion: Option<CompletionTicket>,
    ) {
        let k = key(&snapshot);
        let generation = snapshot.generation.clone();
        let mut job = Some(DeliveryJob {
            snapshot,
            bundle,
            focus_type,
            event_number,
            resident,
            _completion: completion,
        });
        let mut worker = None;
        {
            let mut inner = self.lock();
            if !inner.closed {
                if let Some(queue) = inner.queues.get_mut(&k).filter(|q| {
                    q.generation
                        .same_generation(&job.as_ref().unwrap().snapshot.generation)
                }) {
                    if queue.worker {
                        queue.pending.push_back(job.take().unwrap());
                    } else if let Ok(permit) = Arc::clone(&self.worker_slots).try_acquire_owned() {
                        queue.worker = true;
                        queue.pending.push_back(job.take().unwrap());
                        inner.stats.notification_workers += 1;
                        worker = Some(permit);
                    } else {
                        inner.stats.dropped_worker_full += 1;
                        warn!(tenant_id = %k.0, subscription_id = %k.1, "Subscription notification shed: worker retirement limit (drop-new)");
                    }
                }
            }
        }
        drop(job);
        if let Some(permit) = worker {
            let core = Arc::clone(core);
            let state = Arc::clone(self);
            tokio::spawn(async move {
                let mut lease = WorkerLease {
                    state: Arc::clone(&state),
                    _permit: permit,
                    key: k.clone(),
                    generation: generation.clone(),
                    released: false,
                };
                loop {
                    let Some(job) = state.next_job(&k, &generation) else {
                        lease.released = true;
                        break;
                    };
                    let delivery = AssertUnwindSafe(core.dispatch_with_retry(
                        &job.snapshot,
                        &job.bundle,
                        "event-notification",
                        Some(job.event_number),
                        Some(&job.focus_type),
                        &state,
                    ))
                    .catch_unwind()
                    .await;
                    if delivery.is_err() {
                        // A delivery that panics is a failed delivery, so a
                        // Subscription that panics every time reaches the
                        // error and off thresholds like any failing one. The
                        // worker then ends without handing its queue back, and
                        // the lease drops what was queued behind this job.
                        state.lock().stats.panicked_deliveries += 1;
                        core.handle_delivery_failure(
                            &job.snapshot,
                            &state,
                            chrono::Utc::now().timestamp(),
                        )
                        .await;
                        break;
                    }
                    drop(job);
                }
            });
        }
    }
    fn next_job(&self, key: &Key, generation: &GenerationToken) -> Option<DeliveryJob> {
        let mut inner = self.lock();
        let queue = inner
            .queues
            .get_mut(key)
            .filter(|q| q.generation.same_generation(generation))?;
        let job = queue.pending.pop_front();
        if let Some(mut job) = job {
            job.resident.activate(&mut inner);
            Some(job)
        } else {
            // A reservation can exist before its bundle is published. Release
            // worker ownership, retain that queue, and let submit start its worker.
            queue.worker = false;
            if queue.resident == 0 {
                inner.queues.remove(key);
            }
            None
        }
    }

    pub(super) async fn attempt(
        self: &Arc<Self>,
        snapshot: &SubscriptionSnapshot,
    ) -> Option<AttemptGuard> {
        let mut lease = AttemptLease::join(self, &snapshot.subscription.tenant_id)?;
        tokio::select! {
            biased;
            _ = self.closed() => return None,
            _ = snapshot.generation.cancelled() => return None,
            granted = &mut lease.granted => granted.ok()?,
        };
        let mut inner = self.lock();
        if inner.closed || snapshot.generation.is_cancelled() {
            return None;
        }
        inner.stats.active_attempts += 1;
        Some(AttemptGuard {
            state: Arc::clone(self),
            _lease: lease,
        })
    }
    pub(super) async fn run<F: std::future::Future>(
        &self,
        snapshot: &SubscriptionSnapshot,
        future: F,
    ) -> Option<F::Output> {
        tokio::select! { biased; _ = self.closed() => None, _ = snapshot.generation.cancelled() => None, result = future => Some(result) }
    }
}
/// A queue's worker. `released` is set once [`SchedulerState::next_job`] has
/// handed ownership of the queue back; a worker dropped before that (its task
/// panicked or was aborted) releases it here, or the queue would keep
/// `worker` set and every later notification for it would wait forever.
struct WorkerLease {
    state: Arc<SchedulerState>,
    _permit: OwnedSemaphorePermit,
    key: Key,
    generation: GenerationToken,
    released: bool,
}
impl Drop for WorkerLease {
    fn drop(&mut self) {
        let stranded = {
            let mut inner = self.state.lock();
            inner.stats.notification_workers -= 1;
            if self.released {
                VecDeque::new()
            } else {
                let mut stranded = VecDeque::new();
                if let Some(queue) = inner
                    .queues
                    .get_mut(&self.key)
                    .filter(|q| q.generation.same_generation(&self.generation))
                {
                    queue.worker = false;
                    stranded = std::mem::take(&mut queue.pending);
                    if queue.resident == 0 {
                        inner.queues.remove(&self.key);
                    }
                }
                stranded
            }
        };
        if !self.released {
            warn!(
                tenant_id = %self.key.0,
                subscription_id = %self.key.1,
                dropped = stranded.len(),
                "Subscription notification worker stopped unexpectedly; its queued notifications were dropped"
            );
        }
        // Dropping the jobs releases their resident budget, which locks the
        // state again, so it happens after the guard above is gone.
        drop(stranded);
    }
}
pub(super) struct AttemptGuard {
    state: Arc<SchedulerState>,
    _lease: AttemptLease,
}
impl Drop for AttemptGuard {
    fn drop(&mut self) {
        self.state.lock().stats.active_attempts -= 1;
    }
}
/// One attempt's place among the attempt slots: a waiter until it is granted
/// a slot, then the holder of that slot. Dropping it leaves the queue or
/// frees the slot, and hands the free slots to the attempts that wait.
struct AttemptLease {
    state: Arc<SchedulerState>,
    tenant: String,
    arrival: u64,
    granted: oneshot::Receiver<()>,
}
impl AttemptLease {
    fn join(state: &Arc<SchedulerState>, tenant: &str) -> Option<Self> {
        let mut inner = state.lock();
        if inner.closed {
            return None;
        }
        let (waiter, granted) = oneshot::channel();
        let arrival = inner.attempt_slots.order.enqueue(tenant, waiter);
        inner.attempt_slots.grant();
        Some(Self {
            state: Arc::clone(state),
            tenant: tenant.to_string(),
            arrival,
            granted,
        })
    }
}
impl Drop for AttemptLease {
    fn drop(&mut self) {
        let mut inner = self.state.lock();
        let slots = &mut inner.attempt_slots;
        // A waiter that is no longer in the queue was granted its slot.
        if slots.order.remove(&self.tenant, self.arrival).is_none() {
            slots.order.finish(&self.tenant);
            slots.free += 1;
        }
        slots.grant();
    }
}
/// A running activation. Dropping it removes the activation's entry, which
/// wakes whoever waits on it, however the task ended: an entry left behind by
/// a task that panicked or was aborted would stay `running` forever.
struct ActivationLease {
    state: Arc<SchedulerState>,
    permit: Option<OwnedSemaphorePermit>,
    key: Key,
    generation: GenerationToken,
}
impl Drop for ActivationLease {
    fn drop(&mut self) {
        let removed = {
            let mut inner = self.state.lock();
            inner.stats.active_activations -= 1;
            inner.activation_order.finish(&self.key.0);
            if inner
                .activations
                .get(&self.key)
                .is_some_and(|a| a.snapshot.generation.same_generation(&self.generation))
            {
                inner.remove_activation(&self.key)
            } else {
                None
            }
        };
        drop(removed);
        self.permit.take();
        self.state.activation_wake.notify_one();
    }
}

pub(super) struct SchedulerOwner {
    pub(super) state: Arc<SchedulerState>,
    sender: mpsc::Sender<EventWork>,
    receiver: Mutex<Option<mpsc::Receiver<EventWork>>>,
    started: Mutex<bool>,
}
impl SchedulerOwner {
    pub(super) fn new(config: &SubscriptionConfig) -> Self {
        let (sender, receiver) = mpsc::channel(config.event_queue_capacity);
        let (shutdown, _) = watch::channel(false);
        Self {
            state: Arc::new(SchedulerState {
                inner: Mutex::new(Inner {
                    stats: DispatchSnapshot {
                        event_queue_capacity: config.event_queue_capacity,
                        event_queue_capacity_per_tenant: config
                            .event_queue_capacity_per_tenant
                            .unwrap_or(config.event_queue_capacity),
                        max_pending_notifications: config.max_pending_notifications,
                        per_subscription_queue_capacity: config.per_subscription_queue_capacity,
                        max_pending_notifications_per_tenant: config
                            .max_pending_notifications_per_tenant
                            .unwrap_or(config.max_pending_notifications),
                        dispatch_concurrency: config.dispatch_concurrency,
                        dispatch_concurrency_per_tenant: config
                            .dispatch_concurrency_per_tenant
                            .unwrap_or(config.dispatch_concurrency),
                        handshake_concurrency: config.handshake_concurrency,
                        handshake_concurrency_per_tenant: config
                            .handshake_concurrency_per_tenant
                            .unwrap_or(config.handshake_concurrency),
                        ingress_queued: 0,
                        evaluating_events: 0,
                        resident_notifications: 0,
                        queued_notifications: 0,
                        active_notifications: 0,
                        notification_workers: 0,
                        active_attempts: 0,
                        pending_activations: 0,
                        active_activations: 0,
                        dropped_ingress_full: 0,
                        dropped_ingress_tenant_full: 0,
                        dropped_ingress_closed: 0,
                        dropped_global_full: 0,
                        dropped_tenant_full: 0,
                        dropped_subscription_full: 0,
                        dropped_worker_full: 0,
                        panicked_deliveries: 0,
                        panicked_activations: 0,
                    },
                    queues: HashMap::new(),
                    tenant_resident: HashMap::new(),
                    attempt_slots: AttemptSlots::new(
                        config.dispatch_concurrency,
                        config
                            .dispatch_concurrency_per_tenant
                            .unwrap_or(config.dispatch_concurrency),
                    ),
                    tenant_ingress: HashMap::new(),
                    activations: HashMap::new(),
                    activation_order: ActivationOrder::default(),
                    closed: false,
                }),
                shutdown,
                activation_wake: Notify::new(),
                ingress_slots: Arc::new(Semaphore::new(config.event_queue_capacity)),
                worker_slots: Arc::new(Semaphore::new(config.max_pending_notifications)),
                activation_slots: Arc::new(Semaphore::new(config.handshake_concurrency)),
            }),
            sender,
            receiver: Mutex::new(Some(receiver)),
            started: Mutex::new(false),
        }
    }
    pub(super) fn start(&self, core: &Arc<EngineCore>) -> bool {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let mut started = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if self.state.lock().closed {
            return false;
        }
        if *started {
            return true;
        }
        let mut receiver = self
            .receiver
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap();
        let state = Arc::clone(&self.state);
        let ingress_core = Arc::clone(core);
        runtime.spawn(async move {
            loop {
                let work = tokio::select! { biased; _ = state.closed() => break, work = receiver.recv() => work };
                let Some(work) = work else { break; };
                let EventWork { event, completion, ingress } = work;
                let _evaluating = ingress.begin_evaluation(&state);
                ingress_core.evaluate_event(&event, &state, &completion);
            }
        });
        let state = Arc::clone(&self.state);
        let core = Arc::clone(core);
        runtime.spawn(async move {
            loop {
                // Notify retains a permit when completion occurs before this wait.
                let wake = state.activation_wake.notified();
                loop {
                    let Ok(permit) = Arc::clone(&state.activation_slots).try_acquire_owned() else {
                        break;
                    };
                    let next = state.lock().start_next_activation();
                    let Some((k, snapshot)) = next else {
                        break;
                    };
                    let state = Arc::clone(&state);
                    let core = Arc::clone(&core);
                    tokio::spawn(async move {
                        let _lease = ActivationLease {
                            state: Arc::clone(&state),
                            permit: Some(permit),
                            key: k,
                            generation: snapshot.generation.clone(),
                        };
                        if core.manager.is_current(&snapshot) && !snapshot.generation.is_cancelled()
                        {
                            let activation =
                                AssertUnwindSafe(core.activate_subscription(&snapshot, &state))
                                    .catch_unwind()
                                    .await;
                            if activation.is_err() {
                                // A handshake that panics is a failed handshake.
                                state.lock().stats.panicked_activations += 1;
                                warn!(
                                    tenant_id = %snapshot.subscription.tenant_id,
                                    subscription_id = %snapshot.subscription.id,
                                    "Subscription activation stopped unexpectedly; marking it as error"
                                );
                                core.transition_status(
                                    &snapshot,
                                    SubscriptionStatusCode::Error,
                                    &state,
                                )
                                .await;
                            }
                        }
                    });
                }
                tokio::select! { biased; _ = state.closed() => break, _ = wake => {} }
            }
        });
        *started = true;
        true
    }
    /// Admits one resource event of `tenant`, or sheds it without calling
    /// `build` when the ingress queue, or the tenant's share of it, is full.
    pub(super) fn enqueue(
        &self,
        tenant: &str,
        build: impl FnOnce() -> ResourceEvent,
        receipt: bool,
    ) -> Option<oneshot::Receiver<()>> {
        // The mpsc permit is released inside recv(), before the consumer can
        // update diagnostics. This independent reservation spans that handoff.
        let ingress_permit = match Arc::clone(&self.state.ingress_slots).try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                self.state.lock().stats.dropped_ingress_full += 1;
                warn!(tenant_id = %tenant, "Subscription resource event shed: ingress queue full (drop-new)");
                return None;
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                self.state.lock().stats.dropped_ingress_closed += 1;
                warn!(tenant_id = %tenant, "Subscription resource event shed: ingress closed");
                return None;
            }
        };
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.state.lock().stats.dropped_ingress_full += 1;
                warn!(tenant_id = %tenant, "Subscription resource event shed: ingress queue full (drop-new)");
                return None;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.state.lock().stats.dropped_ingress_closed += 1;
                warn!(tenant_id = %tenant, "Subscription resource event shed: ingress closed");
                return None;
            }
        };
        {
            let mut inner = self.state.lock();
            if inner.closed {
                inner.stats.dropped_ingress_closed += 1;
                return None;
            }
            if inner.tenant_ingress.get(tenant).copied().unwrap_or(0)
                >= inner.stats.event_queue_capacity_per_tenant
            {
                inner.stats.dropped_ingress_tenant_full += 1;
                warn!(tenant_id = %tenant, "Subscription resource event shed: tenant share of the ingress queue full (drop-new)");
                return None;
            }
            *inner.tenant_ingress.entry(tenant.to_string()).or_default() += 1;
            inner.stats.ingress_queued += 1;
        }
        let ingress = IngressGuard {
            state: Arc::downgrade(&self.state),
            permit: Some(ingress_permit),
            tenant: tenant.to_string(),
        };
        let (completion, receiver) = if receipt {
            let (ticket, receiver) = CompletionTicket::new();
            (Some(ticket), Some(receiver))
        } else {
            (None, None)
        };
        permit.send(EventWork {
            event: build(),
            completion,
            ingress,
        });
        receiver
    }
}
impl Drop for SchedulerOwner {
    fn drop(&mut self) {
        self.state.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResourceEventType;
    use crate::engine::SubscriptionEngine;
    use crate::manager::SubscriptionStatusCode;
    use crate::topics::{ResourceTrigger, TopicDefinition};
    use helios_fhir::FhirVersion;
    use helios_persistence::tenant::TenantId;
    use serde_json::json;
    use std::time::Duration;

    fn engine(limit: usize) -> SubscriptionEngine {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                event_queue_capacity: 1,
                max_pending_notifications: limit,
                per_subscription_queue_capacity: 1,
                // These tests drive one tenant against the global budget.
                max_pending_notifications_per_tenant: Some(limit),
                dispatch_concurrency: 1,
                handshake_concurrency: 1,
                allow_private_endpoints: true, // receivers are on loopback
                ..Default::default()
            },
            "http://localhost".into(),
        );
        engine.topic_registry().add_topic(
            "tenant",
            TopicDefinition {
                canonical_url: "topic".into(),
                title: None,
                resource_triggers: vec![ResourceTrigger {
                    resource_type: "Patient".into(),
                    interactions: vec![ResourceEventType::Create],
                    fhirpath_criteria: None,
                }],
                can_filter_by: vec![],
                notification_shape: vec![],
            },
        );
        engine
    }
    fn snapshot(engine: &SubscriptionEngine, id: &str) -> SubscriptionSnapshot {
        snapshot_with_endpoint(engine, id, "http://localhost/hook")
    }
    fn snapshot_with_endpoint(
        engine: &SubscriptionEngine,
        id: &str,
        endpoint: &str,
    ) -> SubscriptionSnapshot {
        let resource =
            crate::manager::tests::build_subscription_json("topic", "rest-hook", Some(endpoint));
        engine
            .manager()
            .register("tenant", id, &resource, FhirVersion::default())
            .unwrap();
        engine
            .manager()
            .update_status("tenant", id, SubscriptionStatusCode::Active)
            .unwrap();
        engine.manager().get_snapshot("tenant", id).unwrap()
    }
    fn event() -> ResourceEvent {
        ResourceEvent {
            tenant_id: TenantId::new("tenant"),
            fhir_version: FhirVersion::default(),
            resource_type: "Patient".into(),
            resource_id: "p1".into(),
            version_id: "1".into(),
            event_type: ResourceEventType::Create,
            resource: Some(json!({"resourceType":"Patient","id":"p1"})),
            previous_resource: None,
            timestamp: chrono::Utc::now(),
        }
    }
    async fn settle(check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !check() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("scheduler made progress");
    }
    #[tokio::test]
    async fn ingress_reserves_before_build_and_close_resolves_buffered_receipts() {
        let engine = engine(2);
        let owner = &engine.scheduler;
        let receipt = owner.enqueue("tenant", event, true).unwrap();
        assert!(
            owner
                .enqueue(
                    "tenant",
                    || panic!("full admission must not clone/build"),
                    false
                )
                .is_none()
        );
        assert_eq!(owner.state.snapshot().dropped_ingress_full, 1);
        owner.state.close();
        drop(owner.receiver.lock().unwrap().take());
        receipt.await.unwrap();
        assert_eq!(owner.state.snapshot().ingress_queued, 0);
        assert!(
            owner
                .enqueue(
                    "tenant",
                    || panic!("closed admission must not build"),
                    false
                )
                .is_none()
        );
        assert_eq!(owner.state.snapshot().dropped_ingress_closed, 1);
    }
    #[tokio::test]
    async fn received_event_holds_ingress_budget_until_atomic_evaluation_handoff() {
        let engine = engine(2);
        let owner = &engine.scheduler;
        let receipt = owner.enqueue("tenant", event, true).unwrap();
        let mut receiver = owner.receiver.lock().unwrap().take().unwrap();
        let work = receiver.try_recv().unwrap(); // mpsc has released its slot
        assert_eq!(owner.sender.capacity(), 1);
        assert_eq!(
            (
                owner.state.snapshot().ingress_queued,
                owner.state.snapshot().evaluating_events
            ),
            (1, 0)
        );
        assert!(
            owner
                .enqueue(
                    "tenant",
                    || panic!("received but not evaluating still owns the ingress slot"),
                    false
                )
                .is_none()
        );
        assert_eq!(owner.state.snapshot().ingress_queued, 1);
        let EventWork {
            event: first,
            completion,
            ingress,
        } = work;
        let evaluating = ingress.begin_evaluation(&owner.state);
        let snapshot = owner.state.snapshot();
        assert_eq!(
            (snapshot.ingress_queued, snapshot.evaluating_events),
            (0, 1)
        );
        let second = owner
            .enqueue(
                "tenant",
                || {
                    let snapshot = owner.state.snapshot();
                    assert_eq!(
                        (snapshot.ingress_queued, snapshot.evaluating_events),
                        (1, 1)
                    );
                    event()
                },
                true,
            )
            .unwrap();
        drop(first);
        drop(completion);
        receipt.await.unwrap();
        drop(evaluating);
        drop(receiver.try_recv().unwrap());
        second.await.unwrap();
        let snapshot = owner.state.snapshot();
        assert_eq!(
            (snapshot.ingress_queued, snapshot.evaluating_events),
            (0, 0)
        );
        owner.state.close();
        assert!(owner.state.ingress_slots.is_closed());
        assert!(
            owner
                .enqueue("tenant", || panic!("closed ingress must not build"), false)
                .is_none()
        );
    }

    fn event_of(tenant: &str) -> ResourceEvent {
        ResourceEvent {
            tenant_id: TenantId::new(tenant),
            ..event()
        }
    }
    fn queued_for(owner: &SchedulerOwner, tenant: &str) -> usize {
        owner
            .state
            .lock()
            .tenant_ingress
            .get(tenant)
            .copied()
            .unwrap_or(0)
    }
    #[tokio::test]
    async fn one_tenant_holds_at_most_its_share_of_the_ingress_queue() {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                event_queue_capacity: 4,
                event_queue_capacity_per_tenant: Some(2),
                ..Default::default()
            },
            "http://localhost".into(),
        );
        let owner = &engine.scheduler;
        assert_eq!(owner.state.snapshot().event_queue_capacity_per_tenant, 2);
        for _ in 0..2 {
            owner.enqueue("busy", || event_of("busy"), false);
        }
        for _ in 0..3 {
            owner.enqueue(
                "busy",
                || panic!("a tenant at its share must not clone/build"),
                false,
            );
        }
        let snapshot = owner.state.snapshot();
        assert_eq!(snapshot.ingress_queued, 2);
        assert_eq!(snapshot.dropped_ingress_tenant_full, 3);
        assert_eq!(snapshot.dropped_ingress_full, 0);

        for _ in 0..2 {
            owner.enqueue("quiet", || event_of("quiet"), false);
        }
        let snapshot = owner.state.snapshot();
        assert_eq!(
            snapshot.ingress_queued, 4,
            "another tenant keeps the rest of the queue"
        );
        assert_eq!(queued_for(owner, "busy"), 2);
        assert_eq!(queued_for(owner, "quiet"), 2);

        owner.enqueue("quiet", || panic!("a full queue must not build"), false);
        let snapshot = owner.state.snapshot();
        assert_eq!(snapshot.dropped_ingress_full, 1);
        assert_eq!(snapshot.dropped_ingress_tenant_full, 3);

        let mut receiver = owner.receiver.lock().unwrap().take().unwrap();
        let EventWork {
            event: first,
            completion: _,
            ingress,
        } = receiver.try_recv().unwrap();
        assert_eq!(first.tenant_id.as_str(), "busy");
        let evaluating = ingress.begin_evaluation(&owner.state);
        assert_eq!(
            queued_for(owner, "busy"),
            1,
            "an event under evaluation no longer counts against its tenant"
        );
        owner.enqueue("busy", || event_of("busy"), false);
        assert_eq!(queued_for(owner, "busy"), 2);
        assert_eq!(owner.state.snapshot().ingress_queued, 4);
        assert_eq!(owner.state.snapshot().dropped_ingress_tenant_full, 3);

        drop(evaluating);
        drop(receiver);
        assert_eq!(owner.state.snapshot().ingress_queued, 0);
        assert!(owner.state.lock().tenant_ingress.is_empty());
    }

    #[test]
    fn reservations_cover_global_and_subscriber_capacity_and_failed_build_cleanup() {
        let engine = engine(2);
        let a = snapshot(&engine, "a");
        let b = snapshot(&engine, "b");
        let c = snapshot(&engine, "c");
        let state = &engine.scheduler.state;
        let first = state.reserve(&a).unwrap();
        assert!(state.reserve(&a).is_none());
        let second = state.reserve(&b).unwrap();
        assert!(state.reserve(&c).is_none());
        let view = state.snapshot();
        assert_eq!(view.resident_notifications, 2);
        assert_eq!(view.queued_notifications + view.active_notifications, 2);
        assert_eq!(
            (view.dropped_subscription_full, view.dropped_global_full),
            (1, 1)
        );
        drop(first);
        drop(second);
        assert_eq!(state.snapshot().resident_notifications, 0);
        assert!(state.lock().queues.is_empty());
    }
    #[test]
    fn retirement_preserves_unpublished_reservation_and_old_worker_cannot_remove_replacement() {
        let engine = engine(2);
        let old = snapshot(&engine, "a");
        let state = &engine.scheduler.state;
        let k = key(&old);
        let reservation = state.reserve(&old).unwrap();
        state.lock().queues.get_mut(&k).unwrap().worker = true;
        assert!(state.next_job(&k, &old.generation).is_none());
        assert_eq!(state.lock().queues.get(&k).unwrap().resident, 1);
        assert!(!state.lock().queues.get(&k).unwrap().worker);
        let new = snapshot(&engine, "a");
        state.invalidate_registration("tenant", "a");
        let replacement = state.reserve(&new).unwrap();
        assert!(state.next_job(&k, &old.generation).is_none());
        assert!(
            state
                .lock()
                .queues
                .get(&k)
                .unwrap()
                .generation
                .same_generation(&new.generation)
        );
        drop(reservation);
        drop(replacement);
        assert_eq!(state.snapshot().resident_notifications, 0);
    }
    /// A delivery that panics (here reqwest's header map overflowing on a
    /// snapshot that skipped the registration cap) must not leave its queue
    /// marked as having a worker: the next notification for the same
    /// subscription is still delivered.
    #[tokio::test]
    async fn a_worker_that_panics_releases_its_queue_for_the_next_notification() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&hook)
            .await;
        let engine = engine(4);
        let good = snapshot_with_endpoint(&engine, "a", &hook.uri());
        let mut bad = good.clone();
        bad.subscription.channel.headers = (0..40_000).map(|i| format!("x-h{i}: v")).collect();
        let state = &engine.scheduler.state;

        let resident = state.reserve(&bad).unwrap();
        state.submit(
            &engine.core,
            bad,
            json!({}),
            "Patient".into(),
            1,
            resident,
            None,
        );
        settle(|| {
            let s = state.snapshot();
            s.notification_workers == 0 && s.resident_notifications == 0
        })
        .await;
        assert!(state.lock().queues.is_empty(), "the queue is released");

        let resident = state.reserve(&good).unwrap();
        state.submit(
            &engine.core,
            good,
            json!({}),
            "Patient".into(),
            2,
            resident,
            None,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while hook
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the next notification is delivered");
    }

    /// A delivery that panics counts as a failed delivery, and the
    /// notifications queued behind it give back their budget.
    #[tokio::test]
    async fn a_delivery_that_panics_is_a_failed_delivery_and_frees_what_was_queued_behind_it() {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                max_pending_notifications: 8,
                per_subscription_queue_capacity: 4,
                allow_private_endpoints: true,
                ..Default::default()
            },
            "http://localhost".into(),
        );
        engine.topic_registry().add_topic(
            "tenant",
            TopicDefinition {
                canonical_url: "topic".into(),
                title: None,
                resource_triggers: vec![],
                can_filter_by: vec![],
                notification_shape: vec![],
            },
        );
        let mut bad = snapshot_with_endpoint(&engine, "a", "http://127.0.0.1:9/hook");
        bad.subscription.channel.headers = (0..40_000).map(|i| format!("x-h{i}: v")).collect();
        let state = &engine.scheduler.state;

        // All three are queued before the worker is first polled.
        for n in 1..=3 {
            let resident = state.reserve(&bad).unwrap();
            state.submit(
                &engine.core,
                bad.clone(),
                json!({}),
                "Patient".into(),
                n,
                resident,
                None,
            );
        }
        settle(|| {
            let s = state.snapshot();
            s.notification_workers == 0 && s.resident_notifications == 0
        })
        .await;

        assert!(state.lock().queues.is_empty(), "the queue is released");
        assert_eq!(state.snapshot().panicked_deliveries, 1);
        assert_eq!(
            engine
                .manager()
                .get_snapshot("tenant", "a")
                .unwrap()
                .subscription
                .consecutive_failures,
            1,
            "the panic is counted as a failed delivery"
        );
    }

    /// A handshake that panics (the same header-map overflow, on a snapshot
    /// that skipped the registration cap) must not leave its activation
    /// `running`: its waiter is woken, the Subscription becomes `error`, and
    /// the handshake slot is free for the next activation.
    #[tokio::test]
    async fn an_activation_that_panics_releases_its_entry_and_wakes_its_waiter() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        async fn finished(mut receipt: watch::Receiver<bool>) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !*receipt.borrow_and_update() {
                    if receipt.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
            .expect("the activation's waiter is woken");
        }
        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&hook)
            .await;
        let engine = engine(4); // one handshake slot
        let register = |id: &str| {
            let resource = crate::manager::tests::build_subscription_json(
                "topic",
                "rest-hook",
                Some(&hook.uri()),
            );
            engine
                .manager()
                .register("tenant", id, &resource, FhirVersion::default())
                .unwrap();
            engine.manager().get_snapshot("tenant", id).unwrap()
        };
        let mut bad = register("a");
        bad.subscription.channel.headers = (0..40_000).map(|i| format!("x-h{i}: v")).collect();
        let good = register("b");
        assert!(engine.scheduler.start(&engine.core));
        let state = &engine.scheduler.state;

        finished(state.request_activation(bad)).await;
        settle(|| state.snapshot().active_activations == 0).await;
        assert!(state.lock().activations.is_empty(), "the entry is released");
        assert_eq!(state.snapshot().panicked_activations, 1);
        assert_eq!(
            engine
                .manager()
                .get_snapshot("tenant", "a")
                .unwrap()
                .subscription
                .status,
            SubscriptionStatusCode::Error
        );

        finished(state.request_activation(good)).await;
        assert_eq!(
            engine
                .manager()
                .get_snapshot("tenant", "b")
                .unwrap()
                .subscription
                .status,
            SubscriptionStatusCode::Active,
            "the next activation gets the handshake slot"
        );
    }

    /// One tenant's resident notifications stop at its share of the global
    /// budget, so another tenant still gets a reservation.
    #[tokio::test]
    async fn one_tenant_cannot_take_another_tenants_share_of_the_budget() {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                max_pending_notifications: 4,
                per_subscription_queue_capacity: 1,
                allow_private_endpoints: true,
                ..Default::default()
            },
            "http://localhost".into(),
        );
        for tenant in ["noisy", "quiet"] {
            engine.topic_registry().add_topic(
                tenant,
                TopicDefinition {
                    canonical_url: "topic".into(),
                    title: None,
                    resource_triggers: vec![],
                    can_filter_by: vec![],
                    notification_shape: vec![],
                },
            );
        }
        let subscribe = |tenant: &str, id: &str| {
            let resource = crate::manager::tests::build_subscription_json(
                "topic",
                "rest-hook",
                Some("http://localhost/hook"),
            );
            engine
                .manager()
                .register(tenant, id, &resource, FhirVersion::default())
                .unwrap();
            engine.manager().get_snapshot(tenant, id).unwrap()
        };
        let state = &engine.scheduler.state;
        assert_eq!(state.snapshot().max_pending_notifications_per_tenant, 2);

        let held: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|id| {
                state
                    .reserve(&subscribe("noisy", id))
                    .expect("within the share")
            })
            .collect();
        assert!(state.reserve(&subscribe("noisy", "c")).is_none());
        assert_eq!(state.snapshot().dropped_tenant_full, 1);
        assert_eq!(state.snapshot().dropped_global_full, 0);

        let quiet = state.reserve(&subscribe("quiet", "a"));
        assert!(quiet.is_some(), "the other tenant still has budget");

        drop(held);
        assert!(state.reserve(&subscribe("noisy", "d")).is_some());
        drop(quiet);
    }

    #[tokio::test]
    async fn worker_leases_bound_retirement_and_receipts_close_after_attempt_cancellation() {
        let engine = engine(1);
        let snapshot = snapshot(&engine, "a");
        let state = &engine.scheduler.state;
        // Simulate a retiring worker: resident capacity is free but its lease remains.
        let lease = Arc::clone(&state.worker_slots)
            .acquire_owned()
            .await
            .unwrap();
        let resident = state.reserve(&snapshot).unwrap();
        let (ticket, receipt) = CompletionTicket::new();
        state.submit(
            &engine.core,
            snapshot.clone(),
            json!({}),
            "Patient".into(),
            1,
            resident,
            Some(ticket),
        );
        receipt.await.unwrap();
        assert_eq!(state.snapshot().dropped_worker_full, 1);
        assert_eq!(state.snapshot().resident_notifications, 0);
        drop(lease);
        // A live job waits for an attempt slot; close must cancel the wait.
        let other = snapshot_with_endpoint(&engine, "b", "http://localhost/hook");
        let _attempt = state.attempt(&other).await.unwrap();
        let resident = state.reserve(&snapshot).unwrap();
        let (ticket, receipt) = CompletionTicket::new();
        state.submit(
            &engine.core,
            snapshot,
            json!({}),
            "Patient".into(),
            2,
            resident,
            Some(ticket),
        );
        settle(|| state.snapshot().active_notifications == 1).await;
        state.close();
        tokio::time::timeout(Duration::from_secs(2), receipt)
            .await
            .unwrap()
            .unwrap();
        settle(|| state.snapshot().notification_workers == 0).await;
        assert_eq!(state.snapshot().resident_notifications, 0);
    }
    #[tokio::test]
    async fn aggregate_receipt_needs_no_waiting_task_and_cancellation_stops_backoff() {
        let (initial, mut receiver) = CompletionTicket::new();
        let job = initial.clone();
        drop(initial);
        assert!(matches!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(job);
        receiver.await.unwrap();
        let engine = engine(1);
        let snapshot = snapshot(&engine, "a");
        let sleep = engine
            .scheduler
            .state
            .run(&snapshot, tokio::time::sleep(Duration::from_secs(3600)));
        tokio::pin!(sleep);
        assert!(futures::poll!(&mut sleep).is_pending());
        engine.manager().deregister("tenant", "a");
        assert!(sleep.await.is_none());
    }
    #[tokio::test]
    async fn pending_activation_receipts_coalesce_and_replacement_does_not_clear_new_marker() {
        let engine = engine(1);
        let old = snapshot(&engine, "a");
        let state = &engine.scheduler.state;
        let mut old_receipt = state.request_activation(old.clone());
        let duplicate = state.request_activation(old.clone());
        assert_eq!(state.snapshot().pending_activations, 1);
        engine.manager().deregister("tenant", "a");
        state.invalidate_registration("tenant", "a");
        old_receipt.changed().await.unwrap();
        assert!(*old_receipt.borrow());
        assert!(*duplicate.borrow());
        let replacement = snapshot(&engine, "a");
        let mut new_receipt = state.request_activation(replacement);
        assert!(
            state
                .lock()
                .activations
                .get(&key(&old))
                .is_some_and(|a| !a.snapshot.generation.same_generation(&old.generation))
        );
        state.close();
        new_receipt.changed().await.unwrap();
        assert!(*new_receipt.borrow());
        assert_eq!(state.snapshot().pending_activations, 0);
    }
    #[tokio::test]
    async fn activation_slot_release_revisits_pending_without_another_write() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Exercise slot release with successful handshakes, independently of
        // services or connection-refusal timing on the machine's port 80.
        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&hook)
            .await;
        let mut engine = engine(2);
        Arc::get_mut(&mut engine.core)
            .unwrap()
            .config
            .handshake_initial_delay = Duration::from_millis(50);
        let a = snapshot_with_endpoint(&engine, "a", &hook.uri());
        let b = snapshot_with_endpoint(&engine, "b", &hook.uri());
        assert!(engine.scheduler.start(&engine.core));
        let mut first = engine.scheduler.state.request_activation(a);
        settle(|| engine.dispatch_snapshot().active_activations == 1).await;
        let mut second = engine.scheduler.state.request_activation(b);
        assert_eq!(engine.dispatch_snapshot().pending_activations, 1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !*first.borrow_and_update() {
                first.changed().await.unwrap();
            }
            while !*second.borrow_and_update() {
                second.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        settle(|| engine.dispatch_snapshot().active_activations == 0).await;
        assert_eq!(engine.dispatch_snapshot().pending_activations, 0);
    }

    #[test]
    fn pending_activations_take_turns_by_tenant_in_arrival_order() {
        let key = |tenant: &str, id: &str| (tenant.to_string(), id.to_string());
        let mut order = ActivationOrder::default();
        for id in ["1", "2", "3"] {
            order.push(&key("noisy", id));
        }
        order.push(&key("quiet", "1"));
        assert_eq!(order.start_next(1), Some(key("noisy", "1")));
        order.finish("noisy");
        assert_eq!(order.start_next(1), Some(key("quiet", "1")));
        order.finish("quiet");
        assert_eq!(order.start_next(1), Some(key("noisy", "2")));
        order.finish("noisy");
        assert_eq!(order.start_next(1), Some(key("noisy", "3")));
        order.finish("noisy");
        assert_eq!(order.start_next(1), None);
        assert!(order.pending.is_empty() && order.turns.is_empty() && order.running.is_empty());
    }

    #[test]
    fn a_tenant_at_its_activation_share_is_skipped_and_keeps_its_turn() {
        let key = |tenant: &str, id: &str| (tenant.to_string(), id.to_string());
        let mut order = ActivationOrder::default();
        for id in ["1", "2", "3", "4"] {
            order.push(&key("noisy", id));
        }
        assert_eq!(order.start_next(2), Some(key("noisy", "1")));
        assert_eq!(order.start_next(2), Some(key("noisy", "2")));
        assert_eq!(order.start_next(2), None, "the share is held");
        order.push(&key("quiet", "1"));
        order.push(&key("quiet", "2"));
        assert_eq!(order.start_next(2), Some(key("quiet", "1")));
        order.finish("noisy");
        assert_eq!(order.start_next(2), Some(key("noisy", "3")));
        assert_eq!(order.start_next(2), Some(key("quiet", "2")));
    }

    #[test]
    fn a_removed_pending_activation_leaves_the_order() {
        let key = |tenant: &str, id: &str| (tenant.to_string(), id.to_string());
        let mut order = ActivationOrder::default();
        let first = order.push(&key("a", "1"));
        order.push(&key("a", "2"));
        let only = order.push(&key("b", "1"));
        order.push(&key("c", "1"));
        order.remove("a", first);
        order.remove("b", only);
        assert_eq!(order.turns, ["a", "c"]);
        assert_eq!(order.start_next(1), Some(key("a", "2")));
        assert_eq!(order.start_next(1), Some(key("c", "1")));
        assert_eq!(order.start_next(1), None);
    }

    /// A tenant whose receivers never answer the handshake holds its share of
    /// the activation slots, and another tenant's Subscription still activates.
    #[tokio::test]
    async fn one_tenant_cannot_hold_every_activation_slot() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Connections complete in the backlog and are never accepted.
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stalled_uri = format!("http://{}/hook", stalled.local_addr().unwrap());
        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&hook)
            .await;
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                handshake_concurrency: 4,
                allow_private_endpoints: true,
                ..Default::default()
            },
            "http://localhost".into(),
        );
        for tenant in ["noisy", "quiet"] {
            engine.topic_registry().add_topic(
                tenant,
                TopicDefinition {
                    canonical_url: "topic".into(),
                    title: None,
                    resource_triggers: vec![],
                    can_filter_by: vec![],
                    notification_shape: vec![],
                },
            );
        }
        let register = |tenant: &str, id: &str, endpoint: &str| {
            let resource = crate::manager::tests::build_subscription_json(
                "topic",
                "rest-hook",
                Some(endpoint),
            );
            engine
                .manager()
                .register(tenant, id, &resource, FhirVersion::default())
                .unwrap();
            engine.manager().get_snapshot(tenant, id).unwrap()
        };
        assert!(engine.scheduler.start(&engine.core));
        let state = &engine.scheduler.state;
        assert_eq!(state.snapshot().handshake_concurrency_per_tenant, 2);

        for n in 0..6 {
            state.request_activation(register("noisy", &format!("s{n}"), &stalled_uri));
        }
        settle(|| state.snapshot().active_activations == 2).await;
        assert_eq!(state.snapshot().pending_activations, 4);

        let mut receipt = state.request_activation(register("quiet", "a", &hook.uri()));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !*receipt.borrow_and_update() {
                if receipt.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .expect("the other tenant's activation gets a slot");
        assert_eq!(
            engine
                .manager()
                .get_snapshot("quiet", "a")
                .unwrap()
                .subscription
                .status,
            SubscriptionStatusCode::Active
        );
        settle(|| state.snapshot().active_activations == 2).await;
        assert_eq!(state.snapshot().pending_activations, 4);
    }

    /// The configured share replaces the default of half the slots, and a share
    /// equal to the limit lets one tenant run every slot.
    #[tokio::test]
    async fn the_configured_activation_share_is_used() {
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stalled_uri = format!("http://{}/hook", stalled.local_addr().unwrap());
        for (configured, running) in [(None, 2), (Some(3), 3), (Some(4), 4)] {
            let engine = SubscriptionEngine::new(
                SubscriptionConfig {
                    handshake_concurrency: 4,
                    handshake_concurrency_per_tenant: configured,
                    allow_private_endpoints: true,
                    ..Default::default()
                },
                "http://localhost".into(),
            );
            engine.topic_registry().add_topic(
                "tenant",
                TopicDefinition {
                    canonical_url: "topic".into(),
                    title: None,
                    resource_triggers: vec![],
                    can_filter_by: vec![],
                    notification_shape: vec![],
                },
            );
            assert!(engine.scheduler.start(&engine.core));
            let state = &engine.scheduler.state;
            assert_eq!(state.snapshot().handshake_concurrency_per_tenant, running);
            for n in 0..4 {
                let resource = crate::manager::tests::build_subscription_json(
                    "topic",
                    "rest-hook",
                    Some(&stalled_uri),
                );
                engine
                    .manager()
                    .register(
                        "tenant",
                        &format!("s{n}"),
                        &resource,
                        FhirVersion::default(),
                    )
                    .unwrap();
                state.request_activation(
                    engine
                        .manager()
                        .get_snapshot("tenant", &format!("s{n}"))
                        .unwrap(),
                );
            }
            settle(|| state.snapshot().active_activations == running).await;
            assert_eq!(state.snapshot().pending_activations, 4 - running);
        }
    }

    /// An activation that is removed while it runs gives its slot and its place
    /// in the tenant's share to the next one.
    #[tokio::test]
    async fn a_deleted_subscription_returns_its_activation_share() {
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stalled_uri = format!("http://{}/hook", stalled.local_addr().unwrap());
        let engine = engine(4); // one handshake slot
        let a = snapshot_with_endpoint(&engine, "a", &stalled_uri);
        let b = snapshot_with_endpoint(&engine, "b", &stalled_uri);
        assert!(engine.scheduler.start(&engine.core));
        let state = &engine.scheduler.state;
        state.request_activation(a);
        settle(|| state.snapshot().active_activations == 1).await;
        state.request_activation(b.clone());
        assert_eq!(state.snapshot().pending_activations, 1);

        engine.manager().deregister("tenant", "a");
        state.invalidate_registration("tenant", "a");
        settle(|| {
            let s = state.snapshot();
            s.active_activations == 1 && s.pending_activations == 0
        })
        .await;
        assert!(state.lock().activations.contains_key(&key(&b)));
        assert_eq!(
            state.lock().activation_order.running.get("tenant"),
            Some(&1)
        );

        engine.manager().deregister("tenant", "b");
        state.invalidate_registration("tenant", "b");
        settle(|| state.snapshot().active_activations == 0).await;
        assert!(state.lock().activation_order.running.is_empty());
        assert!(state.lock().activations.is_empty());
    }

    #[tokio::test]
    async fn attempt_waiters_acquire_fairly_and_release_the_slot_between_attempts() {
        let engine = engine(2);
        let a = snapshot(&engine, "a");
        let b = snapshot(&engine, "b");
        let state = &engine.scheduler.state;
        let holder = snapshot(&engine, "holder");
        let held = state.attempt(&holder).await.unwrap();
        let first = state.attempt(&a);
        let second = state.attempt(&b);
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(held);
        let first = first.await.unwrap();
        assert_eq!(state.snapshot().active_attempts, 1);
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        let second = second.await.unwrap();
        assert_eq!(state.snapshot().active_attempts, 1);
        drop(second);
        assert_eq!(state.snapshot().active_attempts, 0);
    }

    fn two_tenant_engine(dispatch_concurrency: usize) -> SubscriptionEngine {
        tenant_engine(dispatch_concurrency, &["noisy", "quiet"])
    }
    fn tenant_engine(dispatch_concurrency: usize, tenants: &[&str]) -> SubscriptionEngine {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                dispatch_concurrency,
                allow_private_endpoints: true,
                ..Default::default()
            },
            "http://localhost".into(),
        );
        for tenant in tenants {
            engine.topic_registry().add_topic(
                tenant,
                TopicDefinition {
                    canonical_url: "topic".into(),
                    title: None,
                    resource_triggers: vec![],
                    can_filter_by: vec![],
                    notification_shape: vec![],
                },
            );
        }
        engine
    }
    /// Slots held plus attempts waiting, per tenant that has either.
    fn attempt_users(state: &SchedulerState) -> HashMap<String, usize> {
        let inner = state.lock();
        let order = &inner.attempt_slots.order;
        let mut users = order.running.clone();
        for (tenant, pending) in &order.pending {
            *users.entry(tenant.clone()).or_default() += pending.len();
        }
        users
    }
    fn subscribe(engine: &SubscriptionEngine, tenant: &str, id: &str) -> SubscriptionSnapshot {
        let resource = crate::manager::tests::build_subscription_json(
            "topic",
            "rest-hook",
            Some("http://localhost/hook"),
        );
        engine
            .manager()
            .register(tenant, id, &resource, FhirVersion::default())
            .unwrap();
        engine.manager().get_snapshot(tenant, id).unwrap()
    }

    /// One tenant's attempts stop at its share of the attempt slots, so
    /// another tenant's attempt starts while the first tenant's are held.
    #[tokio::test]
    async fn one_tenant_cannot_hold_every_attempt_slot() {
        let engine = two_tenant_engine(4);
        let state = &engine.scheduler.state;
        assert_eq!(state.snapshot().dispatch_concurrency, 4);
        assert_eq!(state.snapshot().dispatch_concurrency_per_tenant, 2);
        let a = subscribe(&engine, "noisy", "a");
        let b = subscribe(&engine, "noisy", "b");
        let c = subscribe(&engine, "noisy", "c");
        let q = subscribe(&engine, "quiet", "a");

        let first = state.attempt(&a).await.expect("within the share");
        let second = state.attempt(&b).await.expect("within the share");
        let third = state.attempt(&c);
        tokio::pin!(third);
        assert!(futures::poll!(&mut third).is_pending());
        assert_eq!(state.snapshot().active_attempts, 2);

        let quiet = state
            .attempt(&q)
            .await
            .expect("the other tenant still has a slot");
        assert_eq!(state.snapshot().active_attempts, 3);
        assert!(futures::poll!(&mut third).is_pending());

        drop(first);
        let third = third.await.expect("a released slot goes to the waiter");
        assert_eq!(state.snapshot().active_attempts, 3);

        drop(second);
        drop(third);
        drop(quiet);
        assert_eq!(state.snapshot().active_attempts, 0);
        assert!(attempt_users(state).is_empty());
    }

    /// A tenant waiting for its own share does not queue for the shared
    /// slots, so it cannot delay another tenant that arrives later.
    #[tokio::test]
    async fn tenant_at_its_share_does_not_queue_ahead_of_another_tenant() {
        let engine = two_tenant_engine(2);
        let state = &engine.scheduler.state;
        assert_eq!(state.snapshot().dispatch_concurrency_per_tenant, 1);
        let a = subscribe(&engine, "noisy", "a");
        let b = subscribe(&engine, "noisy", "b");
        let q = subscribe(&engine, "quiet", "a");
        let r = subscribe(&engine, "quiet", "b");

        let held = state.attempt(&a).await.unwrap();
        let noisy_waiter = state.attempt(&b);
        tokio::pin!(noisy_waiter);
        assert!(futures::poll!(&mut noisy_waiter).is_pending());

        let quiet = state.attempt(&q).await.unwrap();
        assert_eq!(state.snapshot().active_attempts, 2);
        drop(quiet);
        assert!(futures::poll!(&mut noisy_waiter).is_pending());
        let quiet = state.attempt(&r).await.unwrap();
        assert_eq!(state.snapshot().active_attempts, 2);

        drop(held);
        drop(quiet);
        let noisy = noisy_waiter.await.unwrap();
        assert_eq!(state.snapshot().active_attempts, 1);
        drop(noisy);
        assert!(attempt_users(state).is_empty());
    }

    /// Two tenants whose attempts hang hold what their shares allow, and a
    /// tenant that holds no slot still gets one at once (#3634).
    #[tokio::test]
    async fn tenants_at_their_share_leave_an_attempt_slot_for_a_tenant_that_holds_none() {
        let engine = tenant_engine(4, &["noisy", "loud", "quiet"]);
        let state = &engine.scheduler.state;
        assert_eq!(state.snapshot().dispatch_concurrency_per_tenant, 2);
        let noisy: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|id| subscribe(&engine, "noisy", id))
            .collect();
        let loud: Vec<_> = ["a", "b"]
            .iter()
            .map(|id| subscribe(&engine, "loud", id))
            .collect();
        let q = subscribe(&engine, "quiet", "a");
        let r = subscribe(&engine, "quiet", "b");

        let noisy_first = state.attempt(&noisy[0]).await.expect("within the share");
        let noisy_second = state.attempt(&noisy[1]).await.expect("within the share");
        let noisy_waiter = state.attempt(&noisy[2]);
        let loud_first = state.attempt(&loud[0]).await.expect("holds no slot yet");
        let loud_waiter = state.attempt(&loud[1]);
        tokio::pin!(noisy_waiter, loud_waiter);
        assert!(futures::poll!(&mut noisy_waiter).is_pending());
        assert!(
            futures::poll!(&mut loud_waiter).is_pending(),
            "a tenant that holds a slot does not take the last free one"
        );
        assert_eq!(state.snapshot().active_attempts, 3);

        let quiet = state.attempt(&q);
        tokio::pin!(quiet);
        let std::task::Poll::Ready(Some(quiet)) = futures::poll!(&mut quiet) else {
            panic!("a tenant that holds no slot gets one while the others hang");
        };
        assert_eq!(state.snapshot().active_attempts, 4);
        drop(quiet);
        let quiet = state.attempt(&r);
        tokio::pin!(quiet);
        let std::task::Poll::Ready(Some(quiet)) = futures::poll!(&mut quiet) else {
            panic!("the slot is there for the next attempt of that tenant");
        };
        assert!(futures::poll!(&mut loud_waiter).is_pending());

        // One free slot stays reserved; a second one goes to the next tenant
        // in turn that is below its share.
        drop(noisy_first);
        assert!(futures::poll!(&mut noisy_waiter).is_pending());
        assert!(futures::poll!(&mut loud_waiter).is_pending());
        assert_eq!(state.snapshot().active_attempts, 3);
        drop(quiet);
        let noisy_third = noisy_waiter.await.expect("idle capacity is used");
        assert!(futures::poll!(&mut loud_waiter).is_pending());
        assert_eq!(state.snapshot().active_attempts, 3);

        drop(loud_first);
        let loud_second = loud_waiter.await.expect("it holds no slot again");
        drop((noisy_second, noisy_third, loud_second));
        assert_eq!(state.snapshot().active_attempts, 0);
        assert!(attempt_users(state).is_empty());
        assert_eq!(state.lock().attempt_slots.free, 4);
    }

    /// A share equal to the concurrency reserves nothing, so a single tenant
    /// uses every slot.
    #[tokio::test]
    async fn a_share_of_every_attempt_slot_reserves_none() {
        let engine = SubscriptionEngine::new(
            SubscriptionConfig {
                dispatch_concurrency: 2,
                dispatch_concurrency_per_tenant: Some(2),
                allow_private_endpoints: true,
                ..Default::default()
            },
            "http://localhost".into(),
        );
        engine.topic_registry().add_topic(
            "noisy",
            TopicDefinition {
                canonical_url: "topic".into(),
                title: None,
                resource_triggers: vec![],
                can_filter_by: vec![],
                notification_shape: vec![],
            },
        );
        let state = &engine.scheduler.state;
        let a = subscribe(&engine, "noisy", "a");
        let b = subscribe(&engine, "noisy", "b");
        let first = state.attempt(&a).await.unwrap();
        let second = state.attempt(&b);
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_ready());
        drop(first);
    }

    #[tokio::test]
    async fn abandoned_and_cancelled_attempt_waiters_release_their_tenant_claim() {
        let engine = two_tenant_engine(2);
        let state = &engine.scheduler.state;
        let a = subscribe(&engine, "noisy", "a");
        let b = subscribe(&engine, "noisy", "b");
        let c = subscribe(&engine, "noisy", "c");
        let users = || attempt_users(state).get("noisy").copied();

        let held = state.attempt(&a).await.unwrap();
        {
            let abandoned = state.attempt(&b);
            tokio::pin!(abandoned);
            assert!(futures::poll!(&mut abandoned).is_pending());
            assert_eq!(users(), Some(2));
        }
        assert_eq!(users(), Some(1));

        let cancelled = state.attempt(&b);
        tokio::pin!(cancelled);
        assert!(futures::poll!(&mut cancelled).is_pending());
        engine.manager().deregister("noisy", "b");
        assert!(cancelled.await.is_none());
        assert_eq!(users(), Some(1));

        drop(held);
        assert_eq!(users(), None);

        let held = state.attempt(&a).await.expect("the slot is free again");
        let closing = state.attempt(&c);
        tokio::pin!(closing);
        assert!(futures::poll!(&mut closing).is_pending());
        state.close();
        assert!(closing.await.is_none());
        drop(held);
        assert_eq!(users(), None);
        assert_eq!(state.snapshot().active_attempts, 0);
    }

    #[tokio::test]
    async fn late_lifecycle_cleanup_preserves_live_replacement_queue_and_activation() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let hook = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&hook)
            .await;
        let engine = engine(2);
        let old = snapshot(&engine, "a");
        let old_reservation = engine.scheduler.state.reserve(&old).unwrap();
        // The new registration invalidates A; B publishes its own work before
        // A's lifecycle caller reaches its cleanup step.
        let resource =
            crate::manager::tests::build_subscription_json("topic", "rest-hook", Some(&hook.uri()));
        let replacement = engine
            .manager()
            .register_snapshot("tenant", "a", &resource, FhirVersion::default(), Some("2"))
            .unwrap();
        let state = &engine.scheduler.state;
        let resident = state
            .reserve(&replacement)
            .expect("obsolete queue cleaned during reservation");
        let (ticket, mut delivery_receipt) = CompletionTicket::new();
        {
            let mut inner = state.lock();
            let queue = inner.queues.get_mut(&key(&replacement)).unwrap();
            queue.worker = true;
            queue.pending.push_back(DeliveryJob {
                snapshot: replacement.clone(),
                bundle: json!({}),
                focus_type: "Patient".into(),
                event_number: 1,
                resident,
                _completion: Some(ticket),
            });
        }
        let mut activation_receipt = state.request_activation(replacement.clone());
        state.invalidate_registration("tenant", "a"); // delayed cleanup from A
        assert!(matches!(
            delivery_receipt.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(!*activation_receipt.borrow());
        assert!(state.lock().queues.contains_key(&key(&replacement)));
        assert_eq!(state.snapshot().pending_activations, 1);
        assert!(engine.scheduler.start(&engine.core));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !*activation_receipt.borrow_and_update() {
                activation_receipt.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            engine
                .manager()
                .get_subscription("tenant", "a")
                .unwrap()
                .status,
            SubscriptionStatusCode::Active
        );
        let job = state
            .next_job(&key(&replacement), &replacement.generation)
            .unwrap();
        drop(job);
        delivery_receipt.await.unwrap();
        drop(old_reservation);
        assert_eq!(state.snapshot().resident_notifications, 0);
    }

    #[test]
    fn late_delete_cleanup_preserves_a_live_recreation() {
        let engine = engine(2);
        let old = snapshot(&engine, "a");
        let state = &engine.scheduler.state;
        let old_resident = state.reserve(&old).unwrap();
        engine.manager().deregister("tenant", "a");
        let recreation = snapshot(&engine, "a");
        let new_resident = state.reserve(&recreation).unwrap();
        let receipt = state.request_activation(recreation.clone());
        state.invalidate_registration("tenant", "a");
        assert!(
            state
                .lock()
                .queues
                .get(&key(&recreation))
                .unwrap()
                .generation
                .same_generation(&recreation.generation)
        );
        assert!(!*receipt.borrow());
        drop(old_resident);
        drop(new_resident);
        state.close();
    }

    #[tokio::test]
    async fn engine_drop_does_not_leave_a_task_ownership_cycle() {
        let engine = engine(1);
        let weak = Arc::downgrade(&engine.core);
        assert!(engine.scheduler.start(&engine.core));
        drop(engine);
        settle(|| weak.upgrade().is_none()).await;
    }
}
