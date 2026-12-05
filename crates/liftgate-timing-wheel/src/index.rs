//! Hierarchical timer index in caller-defined monotonic ticks.
//!
//! The owner assigns dense IDs in `0..len` and controls their lifetime. IDs are
//! indices, not capabilities: cancel an ID before handing it to a new owner.
//! Each ID has at most one deadline. No clock, locks or runtime.
#![forbid(unsafe_code)]

/// Physical bucket: `[level, slot]`, level from 1 (finest ring), slot from 0.
pub type Address = [u8; 2];

/// Slots of every ring above the first.
const UPPER_SLOTS: usize = 64;
const UPPER_BITS: u32 = UPPER_SLOTS.trailing_zeros();
const END: u32 = u32::MAX;

/// A linked-list node. Tick zero cannot be armed, so it doubles as "not armed".
#[derive(Clone, Copy, Default)]
struct Node {
    tick: u64,
    prev: u32,
    next: u32,
}

#[derive(Clone, Copy)]
struct Bucket {
    head: u32,
    tail: u32,
}

impl Default for Bucket {
    fn default() -> Self {
        Self {
            head: END,
            tail: END,
        }
    }
}

/// Buckets of intrusive doubly linked lists, one 16-byte node per ID.
pub struct TimerIndex {
    cursor: u64,
    /// log2 of the first ring's slot count.
    bits: u32,
    nodes: Vec<Node>,
    /// The first ring, then 64 buckets per higher ring, grown on first use.
    buckets: Vec<Bucket>,
}

impl TimerIndex {
    /// The first ring has 32, 64, 128 or 256 slots; higher rings have 64.
    #[must_use]
    pub fn new(slots: u64, cursor: u64) -> Option<Self> {
        matches!(slots, 32 | 64 | 128 | 256).then(|| Self {
            cursor,
            bits: slots.trailing_zeros(),
            nodes: Vec::new(),
            buckets: Vec::new(),
        })
    }

    /// Sets the valid ID range. Shrinking disarms the truncated IDs.
    pub fn resize(&mut self, len: u32) {
        for id in len..self.nodes.len() as u32 {
            self.cancel(id);
        }
        self.nodes.resize(len as usize, Node::default());
    }

    /// Every deadline at or before the cursor has been reported.
    #[must_use]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }

    /// Rings materialized so far, including currently empty ones.
    #[must_use]
    pub fn levels(&self) -> u8 {
        match self.buckets.len().checked_sub(self.first_ring()) {
            None => 0,
            Some(upper) => 1 + (upper / UPPER_SLOTS) as u8,
        }
    }

    fn first_ring(&self) -> usize {
        1 << self.bits
    }

    /// The bucket index for `tick` and the bucket table length that ring needs.
    /// The level is the ring of the highest bit in which `tick` and the cursor differ.
    fn location(&self, tick: u64) -> (usize, usize) {
        let first = self.first_ring();
        let upper = (tick ^ self.cursor) >> self.bits;
        if upper == 0 {
            return (tick as usize & (first - 1), first);
        }
        let level = (63 - upper.leading_zeros()) / UPPER_BITS;
        let start = first + UPPER_SLOTS * level as usize;
        let slot = (tick >> (self.bits + UPPER_BITS * level)) as usize & (UPPER_SLOTS - 1);
        (start + slot, start + UPPER_SLOTS)
    }

    fn address(&self, index: usize) -> Address {
        let first = self.first_ring();
        match index.checked_sub(first) {
            None => [1, index as u8],
            Some(upper) => [2 + (upper / UPPER_SLOTS) as u8, (upper % UPPER_SLOTS) as u8],
        }
    }

    /// Disarms `id` in constant time, wherever it sits in its bucket.
    pub fn cancel(&mut self, id: u32) -> bool {
        let Some(node) = self.nodes.get_mut(id as usize).filter(|n| n.tick != 0) else {
            return false;
        };
        let Node { tick, prev, next } = *node;
        node.tick = 0;
        let (index, _) = self.location(tick);
        if let Some(bucket) = self.buckets.get_mut(index) {
            if prev == END {
                bucket.head = next;
            } else if let Some(n) = self.nodes.get_mut(prev as usize) {
                n.next = next;
            }
            if next == END {
                bucket.tail = prev;
            } else if let Some(n) = self.nodes.get_mut(next as usize) {
                n.prev = prev;
            }
        }
        true
    }

    /// Arms or re-arms `id` for a tick after the cursor and returns its bucket.
    /// An invalid request leaves any existing deadline intact.
    pub fn arm(&mut self, id: u32, tick: u64) -> Option<Address> {
        if tick <= self.cursor || id as usize >= self.nodes.len() {
            return None;
        }
        self.cancel(id);
        self.link(id, tick)
    }

    fn link(&mut self, id: u32, tick: u64) -> Option<Address> {
        let (index, needed) = self.location(tick);
        if needed > self.buckets.len() {
            self.buckets.resize(needed, Bucket::default());
        }
        let bucket = self.buckets.get_mut(index)?;
        let prev = bucket.tail;
        if prev == END {
            bucket.head = id;
        } else if let Some(tail) = self.nodes.get_mut(prev as usize) {
            tail.next = id;
        }
        bucket.tail = id;
        *self.nodes.get_mut(id as usize)? = Node {
            tick,
            prev,
            next: END,
        };
        Some(self.address(index))
    }

    /// Moves the cursor to `tick` and appends every expired ID to `out`.
    pub fn advance_to(&mut self, tick: u64, out: &mut Vec<u32>) {
        self.advance_observed(tick, out, |_, _| {});
    }

    /// Like [`Self::advance_to`], also reporting each ID that cascades to a finer
    /// bucket. A long jump visits each crossed bucket at most once and delivers
    /// overdue IDs directly, without cascade reports, in unspecified order.
    pub fn advance_observed(
        &mut self,
        tick: u64,
        out: &mut Vec<u32>,
        mut cascaded: impl FnMut(u32, Address),
    ) {
        if tick <= self.cursor {
            return;
        }
        let old = std::mem::replace(&mut self.cursor, tick);
        let mut offset = 0;
        let mut shift = 0;
        let mut bits = self.bits;
        // Finest ring first: entries leaving a crossed upper bucket always land in
        // a finer ring, which this loop has already passed, so none is visited twice.
        while offset < self.buckets.len() && shift < 64 {
            let (from, to) = (old >> shift, tick >> shift);
            if from == to {
                break;
            }
            let slots = 1u64 << bits;
            for n in 1..=(to - from).min(slots) {
                let index = offset + ((from + n) & (slots - 1)) as usize;
                let Some(bucket) = self.buckets.get_mut(index) else {
                    continue;
                };
                let mut id = std::mem::take(bucket).head;
                while let Some(node) = self.nodes.get_mut(id as usize) {
                    let (next, deadline) = (node.next, node.tick);
                    if deadline <= tick {
                        node.tick = 0;
                        out.push(id);
                    } else if let Some(address) = self.link(id, deadline) {
                        cascaded(id, address);
                    }
                    id = next;
                }
            }
            offset += slots as usize;
            shift += bits;
            bits = UPPER_BITS;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_linear_reference_across_boundaries_and_large_jumps() {
        assert_eq!(size_of::<Node>(), 16);
        for slots in [32, 64, 128, 256] {
            let mut w = TimerIndex::new(slots, 0).unwrap();
            w.resize(128);
            let mut deadlines = [0u64; 128];
            let mut out = Vec::new();
            let mut seed = 99u64;
            for step in 0..30_000 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let id = (seed >> 32) as usize % deadlines.len();
                let delta = 1 + ((seed >> 20) % (1 << (seed % 22)));
                match step % 7 {
                    0 => {
                        assert_eq!(w.cancel(id as u32), deadlines[id] != 0);
                        deadlines[id] = 0;
                    }
                    1 => {
                        let now = w.cursor() + delta;
                        out.clear();
                        w.advance_to(now, &mut out);
                        out.sort_unstable();
                        let expected: Vec<_> = deadlines
                            .iter_mut()
                            .enumerate()
                            .filter(|(_, d)| **d != 0 && **d <= now)
                            .map(|(i, d)| {
                                *d = 0;
                                i as u32
                            })
                            .collect();
                        assert_eq!(out, expected);
                    }
                    _ => {
                        deadlines[id] = w.cursor() + delta;
                        assert!(w.arm(id as u32, deadlines[id]).is_some());
                    }
                }
            }
        }
    }

    #[test]
    fn rejects_past_and_out_of_range_ids_and_reaches_the_maximum_tick() {
        let mut w = TimerIndex::new(32, 0).unwrap();
        w.resize(3);
        for id in 0..3 {
            assert!(w.arm(id, u64::MAX).is_some());
        }
        assert!(w.arm(0, 0).is_none());
        assert!(w.arm(3, 1).is_none());
        w.resize(1);
        w.resize(3);
        let mut out = vec![];
        w.advance_to(u64::MAX - 1, &mut out);
        assert!(out.is_empty());
        w.advance_to(u64::MAX, &mut out);
        assert_eq!(out, vec![0]);
    }
}
