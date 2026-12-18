//! Admission to rendering: at most `ZPL_RENDER_CONCURRENCY` renders run at once (default:
//! the CPUs available to the process), and overload is turned away early instead of
//! queueing without bound.
//!
//! A request that cannot start rendering right away waits in line, unless
//! `ZPL_RENDER_QUEUE` requests (default 4 per render slot) are already waiting, or it
//! has waited `ZPL_RENDER_MAX_WAIT_MS` (default 5000): then `/render` answers 503 with
//! `Retry-After: 1`. The queue is checked before the body is read as well, so a shed
//! request costs next to nothing. Shed requests are not billed.
//!
//! Keeping renders to the CPU count leaves the async workers free, so `/health` and the
//! body reads of other requests stay fast however busy rendering is.
//!
//! The memory budget ([`RENDER_PERMITS`], one per started MiB of input) is taken in the
//! same wait, so a large batch waiting for memory counts against the same limits.
//!
//! Bodies are read into memory (and inflated, when compressed) before that, so they have
//! a budget of their own, [`BODY_BUDGET_BYTES`], taken as the bytes arrive
//! ([`Admission::reserve_body`]) and held until the render is done: however many requests
//! upload at once, their bodies together stay within it. A request that finds it used up
//! waits (its socket is not read meanwhile) for at most `ZPL_RENDER_MAX_WAIT_MS`, then
//! gets 503 like any other shed request.
//!
//! One caller (an API key, or without keys a client address: an IPv4 address or an IPv6
//! /64) may hold at most [`CALLER_BODY_SHARE`] of that budget across its requests, so a
//! few slow or stalled uploads from one client cannot starve everyone else. A request
//! that would take a caller past its share is answered 429 at once; a caller's only
//! request is never held to it, so a maximum-size body always goes through. Callers are
//! counted in a fixed table of atomic counters ([`CALLER_SLOTS`], each caller in two,
//! keyed with a per-process random hash): no map, lock or allocation per request.

use std::hash::BuildHasher;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::log_every::LogEvery;

pub const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(5);
/// Default queue length per render slot.
pub const QUEUE_PER_SLOT: usize = 4;
/// Rendering needs roughly 8x its input in memory (a 22 MB batch of bitmap labels peaks
/// near 190 MB), so renders share a budget of one maximum-size body per process: a large
/// request waits for its share instead of running the pod out of memory, while small ones
/// (1 permit each) still run side by side.
pub const RENDER_PERMITS: usize = crate::MAX_BODY_BYTES >> 20;
const LOG_INTERVAL: Duration = Duration::from_secs(10);
/// Memory for request bodies being read, waiting or rendering: two maximum-size bodies
/// (non-UTF-8 text counts twice once it becomes a string, see [`crate::zpl_text`]).
pub const BODY_BUDGET_BYTES: usize = 2 * crate::MAX_BODY_BYTES + (crate::MAX_BODY_BYTES >> 1);
/// The unit [`BODY_BUDGET_BYTES`] is taken in; a small label takes one.
pub const BODY_UNIT_BYTES: usize = 64 * 1024;
#[cfg(test)]
const BODY_UNITS: usize = BODY_BUDGET_BYTES / BODY_UNIT_BYTES;
/// The share of the body budget one caller may hold across its requests, as a fraction:
/// 2/5, one maximum-size body with the default budget. Two stalled callers still leave
/// room for everyone else's labels.
pub const CALLER_BODY_SHARE: (usize, usize) = (2, 5);
/// Counters callers are hashed into (a power of two). Each caller takes two and counts as
/// the smaller, so a caller is only held back by another one sharing both of its slots.
pub const CALLER_SLOTS: usize = 4096;

pub struct Admission {
    concurrency: usize,
    max_queue: usize,
    max_wait: Duration,
    slots: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    /// [`BODY_BUDGET_BYTES`], in [`BODY_UNIT_BYTES`].
    bodies: Arc<Semaphore>,
    /// The size of `bodies`, and the most of it one caller may hold.
    body_units: u32,
    caller_units: u32,
    /// Body units held per caller, see [`CALLER_SLOTS`].
    callers: Arc<CallerTable>,
    /// Requests waiting for a slot or for memory.
    waiting: AtomicUsize,
    /// Shed because the queue was full, because the wait ran out, and because the caller
    /// held its share of the body budget.
    shed: LogEvery<3>,
}

/// Why a request was turned away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shed {
    QueueFull,
    WaitedTooLong,
    /// The caller already holds its share of the body budget ([`CALLER_BODY_SHARE`]).
    CallerBudget,
}

/// Who a request body is counted against: the API key, or the client's address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BodyOwner {
    Key(uuid::Uuid),
    /// An IPv4 address, or the /64 of an IPv6 one (what one client usually gets).
    Peer(IpAddr),
}

impl BodyOwner {
    /// The owner for a client at `ip`.
    pub fn peer(ip: IpAddr) -> BodyOwner {
        match ip.to_canonical() {
            IpAddr::V6(v6) => {
                let prefix = u128::from(v6) & !((1u128 << 64) - 1);
                BodyOwner::Peer(IpAddr::V6(prefix.into()))
            }
            v4 => BodyOwner::Peer(v4),
        }
    }
}

/// Body units held per caller: [`CALLER_SLOTS`] counters, callers hashed into two each.
struct CallerTable {
    hasher: std::collections::hash_map::RandomState,
    slots: Box<[AtomicU32]>,
}

impl CallerTable {
    fn new() -> CallerTable {
        CallerTable {
            hasher: std::collections::hash_map::RandomState::new(),
            slots: (0..CALLER_SLOTS).map(|_| AtomicU32::new(0)).collect(),
        }
    }

    fn slots_of(&self, owner: &BodyOwner) -> [u16; 2] {
        let hash = self.hasher.hash_one(owner);
        let mask = CALLER_SLOTS as u64 - 1;
        let a = hash & mask;
        let mut b = (hash >> 32) & mask;
        if b == a {
            b = (a + 1) & mask;
        }
        [a as u16, b as u16]
    }

    /// Adds `units` to both slots; returns what the caller held before (the smaller).
    fn add(&self, [a, b]: [u16; 2], units: u32) -> u32 {
        let before_a = self.slots[a as usize].fetch_add(units, Ordering::Relaxed);
        let before_b = self.slots[b as usize].fetch_add(units, Ordering::Relaxed);
        before_a.min(before_b)
    }

    fn sub(&self, [a, b]: [u16; 2], units: u32) {
        self.slots[a as usize].fetch_sub(units, Ordering::Relaxed);
        self.slots[b as usize].fetch_sub(units, Ordering::Relaxed);
    }
}

/// Units just added to a caller's slots, not yet part of a [`BodyReservation`]: dropping
/// it takes them off again, so a cancelled wait cannot leak them.
struct CallerHold<'a> {
    callers: &'a CallerTable,
    slots: [u16; 2],
    units: u32,
}

impl CallerHold<'_> {
    /// The units now belong to the reservation.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for CallerHold<'_> {
    fn drop(&mut self) {
        self.callers.sub(self.slots, self.units);
    }
}

/// Leave to render; dropping it frees the slot and the memory.
pub struct Ticket {
    _slot: OwnedSemaphorePermit,
    _budget: OwnedSemaphorePermit,
}

impl Admission {
    /// `concurrency` renders at once (at least 1), `max_queue` waiting, each for at most
    /// `max_wait`.
    pub fn new(concurrency: usize, max_queue: usize, max_wait: Duration) -> Admission {
        Admission::with_body_budget(concurrency, max_queue, max_wait, BODY_BUDGET_BYTES)
    }

    /// Like [`new`](Self::new) with a body budget of `body_bytes` instead of
    /// [`BODY_BUDGET_BYTES`] (for tests).
    pub fn with_body_budget(concurrency: usize, max_queue: usize, max_wait: Duration, body_bytes: usize) -> Admission {
        let concurrency = concurrency.max(1);
        let body_units = (body_bytes / BODY_UNIT_BYTES).clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize));
        let caller_units = (body_units * CALLER_BODY_SHARE.0 / CALLER_BODY_SHARE.1).max(1);
        Admission {
            concurrency,
            max_queue,
            max_wait,
            slots: Arc::new(Semaphore::new(concurrency)),
            budget: Arc::new(Semaphore::new(RENDER_PERMITS)),
            bodies: Arc::new(Semaphore::new(body_units)),
            body_units: body_units as u32,
            caller_units: caller_units as u32,
            callers: Arc::new(CallerTable::new()),
            waiting: AtomicUsize::new(0),
            shed: LogEvery::new(LOG_INTERVAL),
        }
    }

    /// The defaults: a render per available CPU.
    pub fn with_defaults() -> Admission {
        let concurrency = default_concurrency();
        Admission::new(concurrency, concurrency * QUEUE_PER_SLOT, DEFAULT_MAX_WAIT)
    }

    /// From `ZPL_RENDER_CONCURRENCY`, `ZPL_RENDER_QUEUE` and `ZPL_RENDER_MAX_WAIT_MS`,
    /// defaults when unset.
    pub fn from_env() -> Result<Admission, String> {
        let var = |name| std::env::var(name).ok();
        from_vars(
            var("ZPL_RENDER_CONCURRENCY").as_deref(),
            var("ZPL_RENDER_QUEUE").as_deref(),
            var("ZPL_RENDER_MAX_WAIT_MS").as_deref(),
        )
    }

    pub fn concurrency(&self) -> usize {
        self.concurrency
    }

    pub fn max_queue(&self) -> usize {
        self.max_queue
    }

    pub fn max_wait(&self) -> Duration {
        self.max_wait
    }

    /// Body budget units free now.
    pub fn available_body_units(&self) -> usize {
        self.bodies.available_permits()
    }

    /// Body units counted against callers, over all caller slots (for tests).
    #[cfg(test)]
    pub(crate) fn caller_units_held(&self) -> u64 {
        self.callers.slots.iter().map(|s| u64::from(s.load(Ordering::Relaxed))).sum()
    }

    /// Whether a new request would be turned away now; checked before reading its body.
    pub fn check(&self) -> Result<(), Shed> {
        if self.slots.available_permits() == 0 && self.waiting.load(Ordering::Relaxed) >= self.max_queue {
            self.note(Shed::QueueFull);
            return Err(Shed::QueueFull);
        }
        Ok(())
    }

    /// Waits for a render slot and `permits` of the memory budget (capped at all of it).
    pub async fn admit(&self, permits: u32) -> Result<Ticket, Shed> {
        let permits = permits.min(RENDER_PERMITS as u32);
        // Free capacity: no queueing (the semaphores are fair, so this never jumps the line).
        if let Ok(budget) = self.budget.clone().try_acquire_many_owned(permits)
            && let Ok(slot) = self.slots.clone().try_acquire_owned()
        {
            return Ok(Ticket { _slot: slot, _budget: budget });
        }

        let waiting = Waiting::enter(&self.waiting);
        if waiting.ahead >= self.max_queue {
            self.note(Shed::QueueFull);
            return Err(Shed::QueueFull);
        }
        let acquire = async {
            let budget = self.budget.clone().acquire_many_owned(permits).await.expect("never closed");
            let slot = self.slots.clone().acquire_owned().await.expect("never closed");
            Ticket { _slot: slot, _budget: budget }
        };
        match tokio::time::timeout(self.max_wait, acquire).await {
            Ok(ticket) => Ok(ticket),
            Err(_) => {
                self.note(Shed::WaitedTooLong);
                Err(Shed::WaitedTooLong)
            }
        }
    }

    /// A reservation for a body counted against `owner`'s share of the budget (`None`:
    /// against the whole budget only).
    pub fn body_reservation(&self, owner: Option<&BodyOwner>) -> BodyReservation {
        BodyReservation {
            permit: None,
            units: 0,
            caller: owner.map(|owner| (self.callers.clone(), self.callers.slots_of(owner))),
        }
    }

    /// Grows `reservation` to cover a body of `bytes` (capped at the whole budget, so one
    /// maximum-size body always fits once the others are done). Free budget is taken at
    /// once; otherwise this waits, at most the maximum wait. Most calls only compare.
    /// A caller past its share ([`CALLER_BODY_SHARE`]) with other bodies in flight is
    /// turned away at once.
    pub async fn reserve_body(&self, reservation: &mut BodyReservation, bytes: usize) -> Result<(), Shed> {
        let needed = bytes.div_ceil(BODY_UNIT_BYTES).clamp(1, self.body_units as usize) as u32;
        if needed <= reservation.units {
            return Ok(());
        }
        let more = needed - reservation.units;
        // The caller's share first: two atomic adds, undone if it is over. From here until
        // the units are in `reservation`, `hold` owns them: every way out (shed, timeout,
        // or this future dropped mid-wait by a deadline or a hung-up client) gives them back.
        let hold = match &reservation.caller {
            Some((callers, slots)) => {
                let others = callers.add(*slots, more).saturating_sub(reservation.units);
                let hold = CallerHold { callers, slots: *slots, units: more };
                if others > 0 && others + needed > self.caller_units {
                    drop(hold);
                    self.note(Shed::CallerBudget);
                    return Err(Shed::CallerBudget);
                }
                Some(hold)
            }
            None => None,
        };
        let permit = match self.bodies.clone().try_acquire_many_owned(more) {
            Ok(permit) => permit,
            Err(_) => match tokio::time::timeout(self.max_wait, self.bodies.clone().acquire_many_owned(more)).await {
                Ok(permit) => permit.expect("never closed"),
                Err(_) => {
                    drop(hold);
                    self.note(Shed::WaitedTooLong);
                    return Err(Shed::WaitedTooLong);
                }
            },
        };
        // No await from here on: the units pass to `reservation`, which gives them back.
        if let Some(hold) = hold {
            hold.keep();
        }
        match &mut reservation.permit {
            Some(held) => held.merge(permit),
            None => reservation.permit = Some(permit),
        }
        reservation.units = needed;
        Ok(())
    }

    /// Counts a shed request; logs the totals at most every [`LOG_INTERVAL`].
    fn note(&self, shed: Shed) {
        self.shed.add(&[(shed as usize, 1)], |[full, late, caller]| {
            tracing::warn!(
                "overloaded: turned away {} render request(s) since the last report \
                 ({full} found {} already waiting, {late} waited {} ms, {caller} were from a client \
                 holding its share of the body budget); rendering {} at once",
                full + late + caller,
                self.max_queue,
                self.max_wait.as_millis(),
                self.concurrency,
            );
        });
    }
}

/// A request body's share of [`BODY_BUDGET_BYTES`]; dropping it gives the share back.
#[derive(Default)]
pub struct BodyReservation {
    permit: Option<OwnedSemaphorePermit>,
    units: u32,
    /// The caller's slots in the caller table, when counted against a caller.
    caller: Option<(Arc<CallerTable>, [u16; 2])>,
}

impl Drop for BodyReservation {
    fn drop(&mut self) {
        if let Some((callers, slots)) = &self.caller
            && self.units > 0
        {
            callers.sub(*slots, self.units);
        }
    }
}

impl BodyReservation {
    /// The bytes reserved, in whole [`BODY_UNIT_BYTES`].
    pub fn bytes(&self) -> usize {
        self.units as usize * BODY_UNIT_BYTES
    }
}

/// Counts a request as waiting while it lives.
struct Waiting<'a> {
    count: &'a AtomicUsize,
    /// Requests that were waiting already.
    ahead: usize,
}

impl<'a> Waiting<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        Waiting { count, ahead: count.fetch_add(1, Ordering::Relaxed) }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

fn default_concurrency() -> usize {
    // Honours cgroup CPU quotas on Linux, so a pod limited to 2 CPUs gets 2.
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn from_vars(concurrency: Option<&str>, queue: Option<&str>, max_wait_ms: Option<&str>) -> Result<Admission, String> {
    let parse = |name: &str, value: Option<&str>| match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => v.parse::<usize>().map(Some).map_err(|_| format!("{name}: expected a whole number, got {v:?}")),
    };
    let concurrency = match parse("ZPL_RENDER_CONCURRENCY", concurrency)? {
        Some(0) => return Err("ZPL_RENDER_CONCURRENCY: must be at least 1".into()),
        Some(n) => n,
        None => default_concurrency(),
    };
    let queue = parse("ZPL_RENDER_QUEUE", queue)?.unwrap_or(concurrency * QUEUE_PER_SLOT);
    let max_wait = match parse("ZPL_RENDER_MAX_WAIT_MS", max_wait_ms)? {
        Some(0) => return Err("ZPL_RENDER_MAX_WAIT_MS: must be at least 1".into()),
        Some(ms) => Duration::from_millis(ms as u64),
        None => DEFAULT_MAX_WAIT,
    };
    Ok(Admission::new(concurrency, queue, max_wait))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn configuration() {
        let admission = from_vars(None, None, None).unwrap();
        assert_eq!(admission.concurrency(), default_concurrency());
        assert_eq!(admission.max_queue(), default_concurrency() * QUEUE_PER_SLOT);
        assert_eq!(admission.max_wait(), DEFAULT_MAX_WAIT);
        let admission = from_vars(Some(" 3 "), None, Some("250")).unwrap();
        assert_eq!((admission.concurrency(), admission.max_queue()), (3, 12));
        assert_eq!(admission.max_wait(), Duration::from_millis(250));
        assert_eq!(from_vars(None, Some("0"), None).unwrap().max_queue(), 0);
        assert!(from_vars(Some("0"), None, None).err().unwrap().contains("ZPL_RENDER_CONCURRENCY"));
        assert!(from_vars(None, Some("-1"), None).err().unwrap().contains("ZPL_RENDER_QUEUE"));
        assert!(from_vars(None, None, Some("0")).err().unwrap().contains("ZPL_RENDER_MAX_WAIT_MS"));
    }

    #[tokio::test]
    async fn bounded_queue_and_wait() {
        let admission = Arc::new(Admission::new(1, 1, Duration::from_millis(100)));
        let ticket = admission.admit(1).await.unwrap();
        assert_eq!(admission.check(), Ok(()), "nobody is waiting yet");

        // The second waits in line; a third finds the line full, before and after reading.
        let second = tokio::spawn({
            let admission = admission.clone();
            async move { admission.admit(1).await.map(drop) }
        });
        while admission.waiting.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(admission.check(), Err(Shed::QueueFull));
        assert_eq!(admission.admit(1).await.err(), Some(Shed::QueueFull));

        // The second gives up after the maximum wait.
        let start = Instant::now();
        assert_eq!(second.await.unwrap(), Err(Shed::WaitedTooLong));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(admission.waiting.load(Ordering::Relaxed), 0);

        // Once the slot is free, requests go straight through.
        drop(ticket);
        let ticket = admission.admit(1).await.unwrap();
        drop(ticket);
        admission.admit(1).await.unwrap();
    }

    #[tokio::test]
    async fn waiting_requests_get_the_slot() {
        let admission = Arc::new(Admission::new(1, 4, Duration::from_secs(5)));
        let ticket = admission.admit(1).await.unwrap();
        let next = tokio::spawn({
            let admission = admission.clone();
            async move { admission.admit(1).await.map(drop) }
        });
        tokio::task::yield_now().await;
        drop(ticket);
        assert_eq!(next.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn body_budget_is_shared() {
        let admission = Admission::new(4, 4, Duration::from_millis(50));
        let mut small = BodyReservation::default();
        admission.reserve_body(&mut small, 10).await.unwrap();
        assert_eq!(small.units, 1);
        admission.reserve_body(&mut small, BODY_UNIT_BYTES).await.unwrap();
        assert_eq!(small.units, 1, "already covered");
        // Bodies that would together pass the budget: the last one waits, then is shed.
        let mut big = BodyReservation::default();
        admission.reserve_body(&mut big, 2 * crate::MAX_BODY_BYTES).await.unwrap();
        let mut other = BodyReservation::default();
        admission.reserve_body(&mut other, BODY_BUDGET_BYTES - 2 * crate::MAX_BODY_BYTES - BODY_UNIT_BYTES).await.unwrap();
        let mut late = BodyReservation::default();
        assert_eq!(admission.reserve_body(&mut late, 1).await, Err(Shed::WaitedTooLong));
        // Finished bodies give their share back.
        drop(big);
        admission.reserve_body(&mut late, crate::MAX_BODY_BYTES).await.unwrap();
        // More than the whole budget is capped at it.
        drop((late, other, small));
        let mut huge = BodyReservation::default();
        admission.reserve_body(&mut huge, usize::MAX).await.unwrap();
        assert_eq!(huge.units as usize, BODY_UNITS);
        assert_eq!(admission.body_units as usize, BODY_UNITS);
    }

    #[tokio::test]
    async fn one_caller_holds_at_most_its_share() {
        // A 1 MiB budget: one caller may hold 2/5 of it (6 of 16 units).
        let admission = Admission::with_body_budget(4, 4, Duration::from_millis(50), 16 * BODY_UNIT_BYTES);
        assert_eq!(admission.caller_units, 6);
        let attacker = BodyOwner::peer("203.0.113.7".parse().unwrap());
        // Stalled bodies from one client: the first may grow past the share (its only body),
        // later ones may not take it past the share, and are turned away at once.
        let mut first = admission.body_reservation(Some(&attacker));
        admission.reserve_body(&mut first, 5 * BODY_UNIT_BYTES).await.unwrap();
        let mut second = admission.body_reservation(Some(&attacker));
        admission.reserve_body(&mut second, BODY_UNIT_BYTES).await.unwrap();
        let start = Instant::now();
        let mut third = admission.body_reservation(Some(&attacker));
        assert_eq!(admission.reserve_body(&mut third, BODY_UNIT_BYTES).await, Err(Shed::CallerBudget));
        assert_eq!(admission.reserve_body(&mut second, 2 * BODY_UNIT_BYTES).await, Err(Shed::CallerBudget));
        assert!(start.elapsed() < Duration::from_millis(40), "no waiting for the global budget");
        // Another address of the same IPv6 /64 is the same client; another client is not.
        let v6 = |ip: &str| BodyOwner::peer(ip.parse().unwrap());
        assert_eq!(v6("2001:db8:1:2::1"), v6("2001:db8:1:2:ffff::9"));
        assert_ne!(v6("2001:db8:1:2::1"), v6("2001:db8:1:3::1"));
        assert_eq!(v6("::ffff:203.0.113.7"), attacker);
        // Everyone else still finds the rest of the budget.
        for i in 0..10u128 {
            let other = BodyOwner::Key(uuid::Uuid::from_u128(i));
            let mut small = admission.body_reservation(Some(&other));
            admission.reserve_body(&mut small, 10).await.unwrap();
        }
        let mut big = admission.body_reservation(Some(&BodyOwner::Key(uuid::Uuid::nil())));
        admission.reserve_body(&mut big, 10 * BODY_UNIT_BYTES).await.unwrap();
        // Giving bodies back gives the share back.
        drop((first, big));
        admission.reserve_body(&mut second, 6 * BODY_UNIT_BYTES).await.unwrap();
        drop(second);
        assert!(admission.callers.slots.iter().all(|s| s.load(Ordering::Relaxed) == 0), "all returned");
        // A caller's only body may still take the whole budget (a maximum-size upload).
        let mut only = admission.body_reservation(Some(&attacker));
        admission.reserve_body(&mut only, usize::MAX).await.unwrap();
        assert_eq!(only.units, 16);
        drop(only);
        assert_eq!(admission.bodies.available_permits(), 16);
        assert!(admission.callers.slots.iter().all(|s| s.load(Ordering::Relaxed) == 0));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_body_wait_gives_the_caller_share_back() {
        let admission = Admission::with_body_budget(4, 4, Duration::from_secs(5), 16 * BODY_UNIT_BYTES);
        let zero = |a: &Admission| a.callers.slots.iter().all(|s| s.load(Ordering::Relaxed) == 0);
        // Someone else holds most of the budget, so the caller's body has to wait for it.
        let mut others = BodyReservation::default();
        admission.reserve_body(&mut others, 14 * BODY_UNIT_BYTES).await.unwrap();
        let caller = BodyOwner::Key(uuid::Uuid::from_u128(7));
        let mut reservation = admission.body_reservation(Some(&caller));
        admission.reserve_body(&mut reservation, BODY_UNIT_BYTES).await.unwrap();
        // The wait is cut short (a read deadline, a dropped connection): nothing may stay
        // counted against the caller beyond what the reservation holds.
        for _ in 0..100 {
            let wait = admission.reserve_body(&mut reservation, 4 * BODY_UNIT_BYTES);
            assert!(tokio::time::timeout(Duration::from_millis(10), wait).await.is_err(), "still waiting");
        }
        assert_eq!(reservation.units, 1);
        drop(reservation);
        assert!(zero(&admission), "dropped waits leaked caller units");
        // The caller is not locked out: its next body goes through once there is room.
        drop(others);
        let mut next = admission.body_reservation(Some(&caller));
        admission.reserve_body(&mut next, 16 * BODY_UNIT_BYTES).await.unwrap();
        drop(next);
        assert!(zero(&admission));
        assert_eq!(admission.bodies.available_permits(), 16);
    }

    #[tokio::test]
    async fn memory_budget_is_shared() {
        let admission = Admission::new(4, 0, Duration::from_millis(50));
        // A maximum-size request takes the whole budget; a small one must wait for it.
        let big = admission.admit(u32::MAX).await.unwrap();
        assert_eq!(admission.admit(1).await.err(), Some(Shed::QueueFull));
        drop(big);
        admission.admit(1).await.unwrap();
    }
}
