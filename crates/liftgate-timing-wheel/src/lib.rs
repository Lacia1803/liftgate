//! A hierarchical timing wheel that owns reference-counted entries.
//!
//! [`TimerIndex`] keeps the rings: dense `u32` IDs linked into buckets by
//! absolute tick. [`ReferenceWheel`] stores one `Arc<T>` per placement on top
//! of it and hands that reference back at the deadline. Placing the same
//! object again only clones its `Arc`, so an entry lives until its last
//! placement expires and its last outside owner lets go. [`TimingWheel`]
//! turns that final release into a one-shot callback.
//!
//! ```
//! use liftgate_timing_wheel::TimingWheel;
//! let mut wheel = TimingWheel::new(64, 0).unwrap();
//! let handle = wheel.after(5, || println!("expired")).unwrap();
//! wheel.advance_to(3);
//! assert!(wheel.renew(5, &handle)); // a second placement, due at tick 8
//! wheel.advance_to(5); // the first placement releases its reference
//! assert!(handle.upgrade().is_some());
//! wheel.advance_to(8); // the last release runs the callback
//! assert!(handle.upgrade().is_none());
//! ```
#![forbid(unsafe_code)]

mod index;
pub use index::{Address, TimerIndex};

use std::{
    num::NonZeroU64,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

/// One placement on one wheel. Another wheel, a reused slot or a later
/// placement of the same object never matches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    wheel: NonZeroU64,
    serial: u64,
    slot: u32,
}

/// What happened to a placement while the wheel advanced.
pub enum Step<'a, T: ?Sized, Tag> {
    /// Still pending: the placement moved down to a finer bucket.
    Cascade {
        tag: &'a Tag,
        entry: &'a T,
        to: Address,
    },
    /// The deadline passed: the wheel hands over the placement's reference.
    Expire { tag: Tag, entry: Arc<T> },
}

struct Route<T: ?Sized, Tag> {
    tag: Tag,
    entry: Arc<T>,
    serial: u64,
}

/// Holds one strong reference per placement, with caller metadata (`Tag`).
/// Moving between rings never touches the reference; only expiry, removal and
/// dropping the wheel release it. Works for any `T`, including trait objects.
pub struct ReferenceWheel<T: ?Sized, Tag = ()> {
    id: NonZeroU64,
    serial: u64,
    index: TimerIndex,
    /// Indexed by `TimerIndex` ID.
    routes: Vec<Option<Route<T, Tag>>>,
    vacant: Vec<u32>,
    /// Reused buffer of expired IDs.
    expired: Vec<u32>,
}

impl<T: ?Sized> ReferenceWheel<T> {
    /// Places another reference to `entry` `delay` ticks from now (zero waits one
    /// tick). Earlier placements stay, so this can only extend the entry's life.
    pub fn insert(&mut self, delay: u64, entry: &Arc<T>) -> bool {
        self.cursor()
            .checked_add(delay.max(1))
            .is_some_and(|tick| self.insert_at(tick, (), entry).is_some())
    }
}

impl<T: ?Sized, Tag> ReferenceWheel<T, Tag> {
    /// See [`TimerIndex::new`] for the accepted slot counts.
    #[must_use]
    pub fn new(slots: u64, cursor: u64) -> Option<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            id: NonZeroU64::new(id)?,
            serial: 0,
            index: TimerIndex::new(slots, cursor)?,
            routes: Vec::new(),
            vacant: Vec::new(),
            expired: Vec::new(),
        })
    }

    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.index.cursor()
    }

    #[must_use]
    pub fn levels(&self) -> u8 {
        self.index.levels()
    }

    /// Places a reference to `entry` at an absolute tick after the cursor.
    /// Returns the placement's ticket and its current bucket.
    pub fn insert_at(&mut self, tick: u64, tag: Tag, entry: &Arc<T>) -> Option<(Ticket, Address)> {
        if tick <= self.cursor() {
            return None;
        }
        let serial = self.serial.checked_add(1)?;
        let slot = match self.vacant.pop() {
            Some(slot) => slot,
            None => {
                let slot = u32::try_from(self.routes.len())
                    .ok()
                    .filter(|s| *s != u32::MAX)?;
                self.index.resize(slot + 1);
                self.routes.push(None);
                slot
            }
        };
        let Some(address) = self.index.arm(slot, tick) else {
            self.vacant.push(slot);
            return None;
        };
        *self.routes.get_mut(slot as usize)? = Some(Route {
            tag,
            entry: Arc::clone(entry),
            serial,
        });
        self.serial = serial;
        let ticket = Ticket {
            wheel: self.id,
            serial,
            slot,
        };
        Some((ticket, address))
    }

    /// Takes a pending placement back with its tag and reference. It never expires.
    pub fn remove(&mut self, ticket: &Ticket) -> Option<(Tag, Arc<T>)> {
        let route = self.routes.get_mut(ticket.slot as usize)?;
        if self.id != ticket.wheel || route.as_ref()?.serial != ticket.serial {
            return None;
        }
        let Route { tag, entry, .. } = route.take()?;
        self.index.cancel(ticket.slot);
        self.vacant.push(ticket.slot);
        Some((tag, entry))
    }

    /// Advances to `tick`, reporting each cascade and handing over each expired
    /// placement. An owner behind a lock can collect the expired references and
    /// drop them after unlocking, so their destructors may re-enter it.
    pub fn advance(&mut self, tick: u64, mut on_step: impl FnMut(Step<'_, T, Tag>)) {
        let Self {
            index,
            routes,
            vacant,
            expired,
            ..
        } = self;
        index.advance_observed(tick, expired, |slot, to| {
            if let Some(Some(route)) = routes.get(slot as usize) {
                on_step(Step::Cascade {
                    tag: &route.tag,
                    entry: &route.entry,
                    to,
                });
            }
        });
        for slot in expired.drain(..) {
            if let Some(Route { tag, entry, .. }) =
                routes.get_mut(slot as usize).and_then(Option::take)
            {
                vacant.push(slot);
                on_step(Step::Expire { tag, entry });
            }
        }
    }
}

type Callback = Box<dyn FnOnce() + Send>;

/// A one-shot callback shared by every placement of one timer. It runs on the
/// thread that drops the last strong reference after a deadline, so keep it
/// short and non-panicking and hand longer work to an executor.
pub struct Timer {
    callback: Mutex<Option<Callback>>,
    /// Alive while the creating wheel is.
    wheel: Weak<()>,
}

impl Timer {
    fn callback(&self) -> std::sync::MutexGuard<'_, Option<Callback>> {
        self.callback.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Disarms every placement, even one an outside owner holds past expiry.
    pub fn cancel(&self) -> bool {
        self.callback().take().is_some()
    }

    /// Not cancelled, and the wheel that created it still exists.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.wheel.strong_count() != 0 && self.callback().is_some()
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let callback = self
            .callback
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if self.wheel.strong_count() != 0
            && let Some(callback) = callback.take()
        {
            callback();
        }
    }
}

/// One-shot callbacks. Handles are weak, so holding one never delays a callback;
/// upgrading one does. Dropping the wheel disarms every timer it created.
pub struct TimingWheel {
    // Fields drop in declaration order: `alive` goes first, so timers released
    // while `entries` drops see a closed wheel and stay silent.
    alive: Arc<()>,
    entries: ReferenceWheel<Timer>,
}

impl TimingWheel {
    /// See [`TimerIndex::new`] for the accepted slot counts.
    #[must_use]
    pub fn new(slots: u64, cursor: u64) -> Option<Self> {
        Some(Self {
            alive: Arc::new(()),
            entries: ReferenceWheel::new(slots, cursor)?,
        })
    }

    /// Runs `callback` `delay` ticks from now (zero waits one tick).
    pub fn after(
        &mut self,
        delay: u64,
        callback: impl FnOnce() + Send + 'static,
    ) -> Option<Weak<Timer>> {
        let timer = Arc::new(Timer {
            callback: Mutex::new(Some(Box::new(callback))),
            wheel: Arc::downgrade(&self.alive),
        });
        if !self.entries.insert(delay, &timer) {
            timer.cancel();
            return None;
        }
        Some(Arc::downgrade(&timer))
    }

    /// Adds a placement `delay` ticks from now. Earlier placements stay, so a
    /// renewal extends the timer and never shortens it.
    pub fn renew(&mut self, delay: u64, handle: &Weak<Timer>) -> bool {
        self.owned(handle)
            .is_some_and(|timer| timer.is_pending() && self.entries.insert(delay, &timer))
    }

    /// Disarms the callback now. Its empty placements leave at their deadlines.
    pub fn cancel(&self, handle: &Weak<Timer>) -> bool {
        self.owned(handle).is_some_and(|timer| timer.cancel())
    }

    /// Advances to `tick`, running each callback whose last reference this releases.
    pub fn advance_to(&mut self, tick: u64) {
        self.entries.advance(tick, |_| {});
    }

    fn owned(&self, handle: &Weak<Timer>) -> Option<Arc<Timer>> {
        handle
            .upgrade()
            .filter(|timer| timer.wheel.ptr_eq(&Arc::downgrade(&self.alive)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn shared_placements_run_the_callback_once_on_the_last_release() {
        let mut wheel = TimingWheel::new(64, 0).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = wheel.after(1, move || tx.send(()).unwrap()).unwrap();
        assert!(wheel.renew(4100, &handle));
        wheel.advance_to(4096);
        let lease = handle.upgrade().unwrap();
        wheel.advance_to(4100);
        assert!(
            rx.try_recv().is_err(),
            "an outside owner delays the callback"
        );
        drop(lease);
        assert!(rx.try_recv().is_ok());
        assert!(handle.upgrade().is_none());
    }

    #[test]
    fn tickets_name_one_placement_on_one_wheel() {
        let entry = Arc::new(42);
        let mut a = ReferenceWheel::new(64, 0).unwrap();
        let mut b = ReferenceWheel::new(64, 0).unwrap();
        let (ticket, _) = a.insert_at(7, (), &entry).unwrap();
        assert!(b.insert(7, &entry));
        assert!(b.remove(&ticket).is_none(), "foreign wheel");
        assert!(a.remove(&ticket).is_some());
        a.insert_at(7, (), &entry).unwrap();
        assert!(a.remove(&ticket).is_none(), "reused slot");
        drop((a, b));
        assert_eq!(Arc::strong_count(&entry), 1);
    }

    #[test]
    fn cancellation_foreign_handles_and_shutdown_never_run_callbacks() {
        let mut a = TimingWheel::new(64, 0).unwrap();
        let mut b = TimingWheel::new(64, 0).unwrap();
        let cancelled = a.after(0, || panic!("cancelled")).unwrap();
        let held = a.after(1, || panic!("wheel dropped")).unwrap();
        assert!(!b.cancel(&held) && !b.renew(2, &held));
        assert!(a.cancel(&cancelled) && !a.renew(2, &cancelled));
        let lease = held.upgrade().unwrap();
        a.advance_to(1);
        assert!(lease.is_pending());
        drop(a);
        assert!(!lease.is_pending());
        drop(lease);
        b.advance_to(1);
        assert!(b.after(u64::MAX, || panic!("overflow")).is_none());
    }
}
