//! Power-of-two ring-buffer reorder queue using RFC 1982 serial number arithmetic (`reorderqueue.c`).
//!
//! Sequence numbers are kept as `u64` like in C, including its 16-bit addition quirk: the C helper
//! adds two `ChiakiSeqNum16` values after integer promotion, so `0xffff + 1` gives `0x10000`, not
//! `0`. Positions and comparisons only look at the low 16 bits, but the raw value is visible in
//! [`ReorderQueue::begin`] (and the Takion video queue compares it as is).

use core::marker::PhantomData;

use crate::types::{seq_num_16_gt, seq_num_16_lt, seq_num_32_gt, seq_num_32_lt};

/// Behavior when a newly pushed sequence number exceeds the available ring capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DropStrategy {
    /// Drop the incoming packet (`CHIAKI_REORDER_QUEUE_DROP_STRATEGY_END`, default).
    #[default]
    End,
    /// Evict oldest packets from the head (`begin`) until the new packet fits
    /// (`CHIAKI_REORDER_QUEUE_DROP_STRATEGY_BEGIN`).
    Begin,
}

/// Serial-number width of a [`ReorderQueue`] (`chiaki_reorder_queue_init_16` / `_32`).
pub trait SeqWidth {
    /// `seq_num_##bits##_add`.
    fn add(a: u64, b: u64) -> u64;
    /// `seq_num_##bits##_gt`.
    fn gt(a: u64, b: u64) -> bool;
    /// `seq_num_##bits##_lt`.
    fn lt(a: u64, b: u64) -> bool;

    #[inline]
    fn ge(a: u64, b: u64) -> bool {
        a == b || Self::gt(a, b)
    }
}

/// 16-bit sequence numbers (Takion AV packet indices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seq16;

/// 32-bit sequence numbers (Takion DATA TSNs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seq32;

impl SeqWidth for Seq16 {
    #[inline]
    fn add(a: u64, b: u64) -> u64 {
        // Promoted to int in C: no wrap at 16 bits.
        u64::from(a as u16) + u64::from(b as u16)
    }

    #[inline]
    fn gt(a: u64, b: u64) -> bool {
        seq_num_16_gt(a as u16, b as u16)
    }

    #[inline]
    fn lt(a: u64, b: u64) -> bool {
        seq_num_16_lt(a as u16, b as u16)
    }
}

impl SeqWidth for Seq32 {
    #[inline]
    fn add(a: u64, b: u64) -> u64 {
        u64::from((a as u32).wrapping_add(b as u32))
    }

    #[inline]
    fn gt(a: u64, b: u64) -> bool {
        seq_num_32_gt(a as u32, b as u32)
    }

    #[inline]
    fn lt(a: u64, b: u64) -> bool {
        seq_num_32_lt(a as u32, b as u32)
    }
}

/// Reordering ring buffer matching `ChiakiReorderQueue` (`reorderqueue.c`).
#[derive(Debug, Clone)]
pub struct ReorderQueue<W: SeqWidth, T> {
    slots: Vec<Option<T>>,
    size_exp: usize,
    begin: u64,
    count: u64,
    drop_strategy: DropStrategy,
    _width: PhantomData<W>,
}

impl<W: SeqWidth, T> ReorderQueue<W, T> {
    /// Creates a queue with `1 << size_exp` slots expecting `seq_num_start` first.
    pub fn new(size_exp: usize, seq_num_start: u64) -> Self {
        let cap = 1usize
            .checked_shl(size_exp as u32)
            .expect("reorder queue size_exp overflow");
        let mut slots = Vec::with_capacity(cap);
        slots.resize_with(cap, || None);
        Self {
            slots,
            size_exp,
            begin: seq_num_start,
            count: 0,
            drop_strategy: DropStrategy::End,
            _width: PhantomData,
        }
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        1usize << self.size_exp
    }

    #[inline]
    fn idx(&self, seq: u64) -> usize {
        (seq as usize) & (self.capacity() - 1)
    }

    /// Sequence number of the next element to pull (raw C value, see the module docs).
    #[inline]
    pub const fn begin(&self) -> u64 {
        self.begin
    }

    #[inline]
    pub const fn count(&self) -> u64 {
        self.count
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub const fn drop_strategy(&self) -> DropStrategy {
        self.drop_strategy
    }

    #[inline]
    pub fn set_drop_strategy(&mut self, strategy: DropStrategy) {
        self.drop_strategy = strategy;
    }

    /// Pushes `(seq_num, item)`, calling `on_drop` for every element dropped on the way, including
    /// the new one when it is a duplicate, too old or does not fit (`chiaki_reorder_queue_push`).
    pub fn push_with_drop<F>(&mut self, seq_num: u64, item: T, mut on_drop: F)
    where
        F: FnMut(u64, T),
    {
        let cap = self.capacity() as u64;
        let mut end = W::add(self.begin, self.count);

        if W::ge(seq_num, self.begin) && W::lt(seq_num, end) {
            let idx = self.idx(seq_num);
            if self.slots[idx].is_some() {
                on_drop(seq_num, item); // received twice
                return;
            }
            self.slots[idx] = Some(item);
            return;
        }

        if W::lt(seq_num, self.begin) {
            on_drop(seq_num, item);
            return;
        }

        if !W::ge(seq_num, end) {
            // Undefined comparison at half the serial-number space.
            if self.count == 0 && self.drop_strategy == DropStrategy::Begin {
                self.begin = seq_num;
                end = seq_num;
            } else {
                on_drop(seq_num, item);
                return;
            }
        }

        let mut free_elems = cap - self.count;
        let mut total_end = W::add(end, free_elems);
        let new_end = W::add(seq_num, 1);
        if W::lt(total_end, new_end) {
            if self.drop_strategy == DropStrategy::End {
                on_drop(seq_num, item);
                return;
            }

            // Drop from the beginning until empty or there is enough space.
            while self.count > 0 && W::lt(total_end, new_end) {
                let idx = self.idx(self.begin);
                if let Some(evicted) = self.slots[idx].take() {
                    on_drop(self.begin, evicted);
                }
                self.begin = W::add(self.begin, 1);
                self.count -= 1;
                free_elems = cap - self.count;
                total_end = W::add(end, free_elems);
            }

            if self.count == 0 {
                self.begin = seq_num;
            }
        }

        // Move the end up to new_end, marking the gap empty.
        end = W::add(self.begin, self.count);
        while W::lt(end, new_end) {
            self.count += 1;
            let idx = self.idx(end);
            self.slots[idx] = None;
            end = W::add(self.begin, self.count);
        }

        let idx = self.idx(seq_num);
        self.slots[idx] = Some(item);
    }

    /// Pushes `(seq_num, item)`, discarding dropped elements.
    pub fn push(&mut self, seq_num: u64, item: T) {
        self.push_with_drop(seq_num, item, |_, _| {});
    }

    /// Pulls the element at `begin` if it arrived (`chiaki_reorder_queue_pull`).
    pub fn pull(&mut self) -> Option<(u64, T)> {
        if self.count == 0 {
            return None;
        }
        let idx = self.idx(self.begin);
        let item = self.slots[idx].take()?;
        let seq = self.begin;
        self.begin = W::add(self.begin, 1);
        self.count -= 1;
        Some((seq, item))
    }

    /// Peeks the element at `begin + index` (`chiaki_reorder_queue_peek`).
    pub fn peek(&self, index: u64) -> Option<(u64, &T)> {
        if index >= self.count {
            return None;
        }
        let seq = W::add(self.begin, index);
        let item = self.slots[self.idx(seq)].as_ref()?;
        Some((seq, item))
    }

    /// Mutable [`Self::peek`].
    pub fn peek_mut(&mut self, index: u64) -> Option<(u64, &mut T)> {
        if index >= self.count {
            return None;
        }
        let seq = W::add(self.begin, index);
        let idx = self.idx(seq);
        let item = self.slots[idx].as_mut()?;
        Some((seq, item))
    }

    /// Drops the element at `begin + index`, shrinking `count` past trailing empty slots
    /// (`chiaki_reorder_queue_drop`).
    pub fn drop_at(&mut self, index: u64) -> Option<(u64, T)> {
        if index >= self.count {
            return None;
        }
        let seq = W::add(self.begin, index);
        let idx = self.idx(seq);
        let removed = self.slots[idx].take()?;

        if index == self.count - 1 {
            loop {
                self.count -= 1;
                if self.count == 0 {
                    break;
                }
                let tail = W::add(self.begin, self.count - 1);
                if self.slots[self.idx(tail)].is_some() {
                    break;
                }
            }
        }
        Some((seq, removed))
    }

    /// Skips the missing elements before the first present one and returns how many were
    /// skipped, or `0` if nothing is present (`takion_av_queue_flush_with_timeout`).
    pub fn skip_missing_head(&mut self) -> u64 {
        let mut skipped = 0u64;
        while skipped < self.count {
            if self.peek(skipped).is_some() {
                break;
            }
            skipped += 1;
        }
        if skipped >= self.count {
            return 0;
        }
        self.begin = W::add(self.begin, skipped);
        self.count -= skipped;
        skipped
    }

    /// Removes every present element in order (what `chiaki_reorder_queue_fini` hands to the
    /// drop callback).
    pub fn drain_all(&mut self) -> Vec<(u64, T)> {
        let mut out = Vec::new();
        for i in 0..self.count {
            let seq = W::add(self.begin, i);
            let idx = self.idx(seq);
            if let Some(item) = self.slots[idx].take() {
                out.push((seq, item));
            }
        }
        self.count = 0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorder_in_order_and_out_of_order_16() {
        let mut q: ReorderQueue<Seq16, u32> = ReorderQueue::new(4, 0xfffd);
        q.push(0xffff, 3);
        q.push(0xfffe, 2);
        assert_eq!(q.pull(), None);
        q.push(0xfffd, 1);
        assert_eq!(q.pull(), Some((0xfffd, 1)));
        assert_eq!(q.pull(), Some((0xfffe, 2)));
        assert_eq!(q.pull(), Some((0xffff, 3)));
        // The C 16-bit addition does not wrap: begin is now 0x10000, and packet 0x0000 compares
        // neither equal to nor after it, so C drops it (kept for bit-exactness).
        assert_eq!(q.begin(), 0x1_0000);
        q.push(0x0001, 5);
        let mut dropped = Vec::new();
        q.push_with_drop(0x0000, 4, |s, v| dropped.push((s, v)));
        assert_eq!(dropped, vec![(0, 4)]);
        assert_eq!(q.pull(), None);
        assert_eq!(q.skip_missing_head(), 1);
        assert_eq!(q.pull(), Some((1, 5)));
    }

    #[test]
    fn reorder_16_bit_wrap_drops_the_packet_at_an_unwrapped_end() {
        // C quirk kept on purpose: with packets queued up to 0xffff the end is 0x10000, and a
        // packet 0x0000 arriving right there is neither inside nor after it, so it is dropped.
        let mut q: ReorderQueue<Seq16, u32> = ReorderQueue::new(4, 0xfffe);
        q.push(0xffff, 2);
        let mut dropped = Vec::new();
        q.push_with_drop(0x0000, 3, |s, v| dropped.push((s, v)));
        assert_eq!(dropped, vec![(0, 3)]);
    }

    #[test]
    fn reorder_drop_strategy_begin_and_end() {
        let mut q_end: ReorderQueue<Seq16, u32> = ReorderQueue::new(2, 0); // cap 4
        let mut dropped = Vec::new();
        q_end.push_with_drop(0, 10, |s, v| dropped.push((s, v)));
        q_end.push_with_drop(4, 14, |s, v| dropped.push((s, v)));
        assert_eq!(dropped, vec![(4, 14)]);

        let mut q_begin: ReorderQueue<Seq16, u32> = ReorderQueue::new(2, 0);
        q_begin.set_drop_strategy(DropStrategy::Begin);
        dropped.clear();
        q_begin.push_with_drop(0, 10, |s, v| dropped.push((s, v)));
        q_begin.push_with_drop(2, 12, |s, v| dropped.push((s, v)));
        q_begin.push_with_drop(4, 14, |s, v| dropped.push((s, v)));
        assert_eq!(dropped, vec![(0, 10)]);
        assert_eq!(q_begin.begin(), 1);
        assert_eq!(q_begin.skip_missing_head(), 1);
        assert_eq!(q_begin.pull(), Some((2, 12)));
    }

    #[test]
    fn reorder_drop_at_tail_shrinks_count() {
        let mut q: ReorderQueue<Seq32, u32> = ReorderQueue::new(3, 10);
        q.push(10, 100);
        q.push(13, 103);
        assert_eq!(q.count(), 4);
        assert_eq!(q.drop_at(3), Some((13, 103)));
        assert_eq!(q.count(), 1);
    }
}
