//! The in-memory index of the read cache: which virtual-disk line each SSD
//! slot holds, which 4 KiB blocks of it are valid, the S3-FIFO replacement
//! queues, and the writes and fills in flight on each line.
//!
//! S3-FIFO (Yang et al., SOSP 2023) keeps a small FIFO queue for new lines
//! (10% of the slots), a main FIFO queue, and a ghost queue of lines recently
//! evicted from the small queue. A line read again while in the small queue
//! moves to the main queue; others leave quickly, so a one-time scan (a game
//! install, a virus scan, a backup) can't flush out the data that is used
//! often.
//!
//! A read counts as "again" only when it touches blocks that were already
//! read since they were cached. Several requests reading through one 256 KiB
//! line in sequence therefore count once, not four times.

use crate::format::{MapEntry, QUEUE_MAIN, QUEUE_SMALL};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queue {
    Free,
    Small,
    Main,
}

#[derive(Clone, Debug)]
pub(crate) struct Slot {
    pub line: u64,
    /// Blocks whose data on the SSD matches the NAS.
    pub valid: u64,
    /// Valid blocks that have been read since they were cached.
    pub referenced: u64,
    /// Increases each time the slot is allocated, so stale queue entries can
    /// be recognized.
    pub epoch: u32,
    /// Requests using the slot's SSD data right now; a pinned slot is never
    /// evicted.
    pub pins: u32,
    /// S3-FIFO access frequency, 0 to 3.
    pub freq: u8,
    pub queue: Queue,
    /// Blocks writeback copied here from the batch ending at `pending_tag`:
    /// not valid until a verify covers that batch (see the writeback
    /// module).
    pub pending: u64,
    pub pending_tag: u64,
}

impl Slot {
    const FREE: Slot = Slot {
        line: 0,
        valid: 0,
        referenced: 0,
        epoch: 0,
        pins: 0,
        freq: 0,
        queue: Queue::Free,
        pending: 0,
        pending_tag: 0,
    };

    /// Neither valid nor pending blocks: a slot that may be given up.
    fn empty(&self) -> bool {
        self.valid == 0 && self.pending == 0
    }
}

/// What [`Index::add_pending`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddPending {
    /// The slot had no pending blocks: these are the first of their batch.
    New,
    /// The slot already held pending blocks of this batch.
    Added,
    /// The slot held pending blocks of an older batch: they were dropped.
    Replaced(u64),
    /// The slot holds pending blocks of a newer batch: these were dropped.
    Refused,
}

/// Writes and fills in flight on one line.
#[derive(Default, Debug)]
pub(crate) struct Busy {
    pub writes: u32,
    pub fills: u32,
    /// Changes whenever a write to the line starts or ends; a fill whose
    /// NAS read may have raced a write sees it change and is discarded.
    pub gen: u64,
    /// Blocks that fills are writing to the SSD.
    pub filling: u64,
}

/// Counters of the index, for statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub slots: u64,
    pub used: u64,
    pub small: u64,
    pub main: u64,
    pub ghost: u64,
    pub evictions: u64,
    pub promotions: u64,
    pub ghost_hits: u64,
    pub alloc_failures: u64,
}

/// Lines recently evicted from the small queue (keys only).
struct Ghost {
    fifo: VecDeque<(u64, u64)>,
    map: HashMap<u64, u64>,
    next: u64,
    cap: usize,
}

impl Ghost {
    fn new(cap: usize) -> Self {
        Ghost { fifo: VecDeque::new(), map: HashMap::new(), next: 0, cap }
    }

    fn insert(&mut self, line: u64) {
        if self.cap == 0 {
            return;
        }
        let tag = self.next;
        self.next += 1;
        self.map.insert(line, tag);
        self.fifo.push_back((line, tag));
        while self.map.len() > self.cap || self.fifo.len() > 2 * self.cap + 16 {
            let Some((l, t)) = self.fifo.pop_front() else { break };
            if self.map.get(&l) == Some(&t) {
                self.map.remove(&l);
            }
        }
    }

    fn take(&mut self, line: u64) -> bool {
        self.map.remove(&line).is_some()
    }
}

pub(crate) struct Index {
    slots: Vec<Slot>,
    map: HashMap<u64, u32>,
    free: Vec<u32>,
    /// Oldest at the front, newest at the back.
    small: VecDeque<(u32, u32)>,
    main: VecDeque<(u32, u32)>,
    small_live: usize,
    main_live: usize,
    small_target: usize,
    main_cap: usize,
    ghost: Ghost,
    busy: HashMap<u64, Busy>,
    promote_min_freq: u8,
    evictions: u64,
    promotions: u64,
    ghost_hits: u64,
    alloc_failures: u64,
}

impl Index {
    pub fn new(slots: u32, small_percent: u32, promote_min_freq: u8) -> Index {
        let n = slots as usize;
        let small_target = (n * small_percent as usize / 100).max(1);
        let main_cap = n.saturating_sub(small_target).max(1);
        Index {
            slots: vec![Slot::FREE; n],
            map: HashMap::with_capacity(n),
            free: (0..slots).rev().collect(),
            small: VecDeque::new(),
            main: VecDeque::new(),
            small_live: 0,
            main_live: 0,
            small_target,
            main_cap,
            ghost: Ghost::new(main_cap),
            busy: HashMap::new(),
            promote_min_freq: promote_min_freq.clamp(1, 3),
            evictions: 0,
            promotions: 0,
            ghost_hits: 0,
            alloc_failures: 0,
        }
    }

    pub fn lookup(&self, line: u64) -> Option<u32> {
        self.map.get(&line).copied()
    }

    pub fn slot(&self, s: u32) -> &Slot {
        &self.slots[s as usize]
    }

    fn current(&self, s: u32, epoch: u32, q: Queue) -> bool {
        let slot = &self.slots[s as usize];
        slot.epoch == epoch && slot.queue == q
    }

    /// Gives `line` a slot with no valid blocks, evicting another line if
    /// needed. `None` if every slot is pinned.
    pub fn allocate(&mut self, line: u64) -> Option<u32> {
        debug_assert!(!self.map.contains_key(&line));
        let s = match self.free.pop() {
            Some(s) => s,
            None => self.evict()?,
        };
        let to_main = self.ghost.take(line);
        if to_main {
            self.ghost_hits += 1;
        }
        let slot = &mut self.slots[s as usize];
        debug_assert_eq!(slot.pins, 0);
        slot.line = line;
        slot.valid = 0;
        slot.referenced = 0;
        slot.freq = 0;
        slot.pending = 0;
        slot.pending_tag = 0;
        slot.epoch = slot.epoch.wrapping_add(1);
        let e = (s, slot.epoch);
        if to_main {
            slot.queue = Queue::Main;
            self.main.push_back(e);
            self.main_live += 1;
        } else {
            slot.queue = Queue::Small;
            self.small.push_back(e);
            self.small_live += 1;
        }
        self.map.insert(line, s);
        Some(s)
    }

    fn evict(&mut self) -> Option<u32> {
        let small_first = self.small_live >= self.small_target || self.main_live == 0;
        let found = if small_first {
            self.evict_small().or_else(|| self.evict_main())
        } else {
            self.evict_main().or_else(|| self.evict_small())
        };
        if found.is_none() {
            self.alloc_failures += 1;
        }
        found
    }

    /// Takes a line out of the small queue: lines read again move to the
    /// main queue, the first other one is evicted and remembered as a ghost.
    fn evict_small(&mut self) -> Option<u32> {
        let mut budget = self.small.len();
        while budget > 0 {
            budget -= 1;
            let (s, ep) = self.small.pop_front()?;
            if !self.current(s, ep, Queue::Small) {
                continue;
            }
            let slot = &mut self.slots[s as usize];
            if slot.pins > 0 {
                self.small.push_back((s, ep));
                continue;
            }
            if slot.freq >= self.promote_min_freq {
                slot.queue = Queue::Main;
                self.small_live -= 1;
                self.main_live += 1;
                self.main.push_back((s, ep));
                self.promotions += 1;
                if self.main_live > self.main_cap {
                    if let Some(f) = self.evict_main() {
                        return Some(f);
                    }
                }
                continue;
            }
            let line = slot.line;
            self.ghost.insert(line);
            self.drop_slot(s);
            self.evictions += 1;
            return Some(s);
        }
        None
    }

    /// Evicts the oldest line of the main queue that was not read since its
    /// last pass; lines that were go round again with a lower frequency.
    fn evict_main(&mut self) -> Option<u32> {
        let mut budget = 4 * self.main.len() + 1;
        while budget > 0 {
            budget -= 1;
            let (s, ep) = self.main.pop_front()?;
            if !self.current(s, ep, Queue::Main) {
                continue;
            }
            let slot = &mut self.slots[s as usize];
            if slot.pins > 0 {
                self.main.push_back((s, ep));
                continue;
            }
            if slot.freq > 0 {
                slot.freq -= 1;
                self.main.push_back((s, ep));
                continue;
            }
            self.drop_slot(s);
            self.evictions += 1;
            return Some(s);
        }
        None
    }

    /// Unmaps a slot without putting it on the free list.
    fn drop_slot(&mut self, s: u32) {
        let slot = &mut self.slots[s as usize];
        match slot.queue {
            Queue::Small => self.small_live -= 1,
            Queue::Main => self.main_live -= 1,
            Queue::Free => return,
        }
        slot.queue = Queue::Free;
        slot.valid = 0;
        slot.referenced = 0;
        slot.freq = 0;
        slot.pending = 0;
        let line = slot.line;
        self.map.remove(&line);
    }

    /// Unmaps a slot and makes it free.
    fn release(&mut self, s: u32) {
        if self.slots[s as usize].queue == Queue::Free {
            return;
        }
        self.drop_slot(s);
        self.free.push(s);
        // Released slots leave stale queue entries; drop them before the
        // queues grow much beyond the live lines.
        if self.small.len() > 2 * self.small_live + 1024 {
            let slots = &self.slots;
            self.small.retain(|&(s, ep)| slots[s as usize].epoch == ep && slots[s as usize].queue == Queue::Small);
        }
        if self.main.len() > 2 * self.main_live + 1024 {
            let slots = &self.slots;
            self.main.retain(|&(s, ep)| slots[s as usize].epoch == ep && slots[s as usize].queue == Queue::Main);
        }
    }

    pub fn pin(&mut self, s: u32) {
        self.slots[s as usize].pins += 1;
    }

    /// Drops a pin; a slot left with no valid or pending blocks becomes
    /// free.
    pub fn unpin(&mut self, s: u32) {
        let slot = &mut self.slots[s as usize];
        slot.pins -= 1;
        if slot.pins == 0 && slot.empty() {
            self.release(s);
        }
    }

    /// Records a read that found `hits` valid: reading blocks again raises
    /// the line's frequency.
    pub fn touch(&mut self, s: u32, hits: u64) {
        let slot = &mut self.slots[s as usize];
        if hits & slot.referenced != 0 {
            slot.freq = (slot.freq + 1).min(3);
        }
        slot.referenced |= hits;
    }

    /// Marks blocks of a pinned slot valid after a fill wrote them.
    pub fn add_valid(&mut self, s: u32, blocks: u64, referenced: u64) {
        let slot = &mut self.slots[s as usize];
        debug_assert!(slot.pins > 0);
        slot.valid |= blocks;
        slot.referenced |= blocks & referenced;
    }

    /// Forgets blocks of a pinned slot (after an SSD read error).
    pub fn drop_blocks(&mut self, s: u32, blocks: u64) {
        let slot = &mut self.slots[s as usize];
        slot.valid &= !blocks;
        slot.referenced &= !blocks;
    }

    /// Forgets blocks of a line (valid or pending), if it is cached; an
    /// unpinned slot left with neither becomes free.
    pub fn invalidate(&mut self, line: u64, blocks: u64) {
        if let Some(s) = self.lookup(line) {
            let slot = &mut self.slots[s as usize];
            slot.valid &= !blocks;
            slot.referenced &= !blocks;
            slot.pending &= !blocks;
            if slot.empty() && slot.pins == 0 {
                self.release(s);
            }
        }
    }

    /// Adds pending blocks of the batch ending at `tag` to a pinned slot.
    /// A slot holds the pending blocks of one batch only: the older batch's
    /// blocks give way.
    pub fn add_pending(&mut self, s: u32, blocks: u64, tag: u64) -> AddPending {
        let slot = &mut self.slots[s as usize];
        debug_assert!(slot.pins > 0);
        if slot.pending == 0 {
            slot.pending = blocks;
            slot.pending_tag = tag;
            return AddPending::New;
        }
        match slot.pending_tag.cmp(&tag) {
            std::cmp::Ordering::Equal => {
                slot.pending |= blocks;
                AddPending::Added
            }
            std::cmp::Ordering::Less => {
                let dropped = slot.pending;
                slot.pending = blocks;
                slot.pending_tag = tag;
                AddPending::Replaced(dropped)
            }
            std::cmp::Ordering::Greater => AddPending::Refused,
        }
    }

    /// The pending blocks of the batch ending at `tag` in slot `s`, if the
    /// slot still holds `line` as allocated at `epoch`.
    pub fn pending_of(&self, s: u32, epoch: u32, line: u64, tag: u64) -> u64 {
        let slot = &self.slots[s as usize];
        if slot.epoch == epoch && slot.line == line && slot.queue != Queue::Free && slot.pending_tag == tag {
            slot.pending
        } else {
            0
        }
    }

    /// Makes `blocks` of a slot's pending blocks valid and drops the rest;
    /// an unpinned slot left empty becomes free.
    pub fn settle_pending(&mut self, s: u32, blocks: u64) {
        let slot = &mut self.slots[s as usize];
        slot.valid |= blocks & slot.pending;
        slot.pending = 0;
        if slot.empty() && slot.pins == 0 {
            self.release(s);
        }
    }

    pub fn busy(&self, line: u64) -> Option<&Busy> {
        self.busy.get(&line)
    }

    pub fn busy_mut(&mut self, line: u64) -> &mut Busy {
        self.busy.entry(line).or_default()
    }

    /// Forgets a line's in-flight record once nothing is in flight.
    pub fn busy_done(&mut self, line: u64) {
        if let Some(b) = self.busy.get(&line) {
            if b.writes == 0 && b.fills == 0 {
                debug_assert_eq!(b.filling, 0);
                self.busy.remove(&line);
            }
        }
    }

    /// Every cached line: (slot, line, valid blocks) (tests).
    #[cfg(test)]
    pub fn cached(&self) -> Vec<(u32, u64, u64)> {
        self.map.iter().map(|(&line, &s)| (s, line, self.slots[s as usize].valid)).collect()
    }

    pub fn idle(&self) -> bool {
        self.busy.is_empty() && self.slots.iter().all(|s| s.pins == 0)
    }

    pub fn stats(&self) -> IndexStats {
        IndexStats {
            slots: self.slots.len() as u64,
            used: self.map.len() as u64,
            small: self.small_live as u64,
            main: self.main_live as u64,
            ghost: self.ghost.map.len() as u64,
            evictions: self.evictions,
            promotions: self.promotions,
            ghost_hits: self.ghost_hits,
            alloc_failures: self.alloc_failures,
        }
    }

    /// The cached lines, small queue then main queue, oldest first.
    pub fn export(&self) -> Vec<MapEntry> {
        let mut out = Vec::with_capacity(self.map.len());
        for (q, queue, code) in [(&self.small, Queue::Small, QUEUE_SMALL), (&self.main, Queue::Main, QUEUE_MAIN)] {
            for &(s, ep) in q {
                if self.current(s, ep, queue) {
                    let slot = &self.slots[s as usize];
                    if slot.valid != 0 {
                        out.push(MapEntry {
                            line: slot.line,
                            valid: slot.valid,
                            referenced: slot.referenced,
                            slot: s,
                            freq: slot.freq,
                            queue: code,
                        });
                    }
                }
            }
        }
        out
    }

    /// Loads a saved map into an empty index. On error the index is left
    /// half-loaded and must be thrown away.
    pub fn import(&mut self, entries: &[MapEntry], lines: u64) -> Result<(), String> {
        assert!(self.map.is_empty(), "import into a used index");
        let n = self.slots.len();
        let mut used = vec![false; n];
        for e in entries {
            let s = e.slot as usize;
            if s >= n || used[s] {
                return Err(format!("slot {} is out of range or used twice", e.slot));
            }
            if e.line >= lines || self.map.contains_key(&e.line) {
                return Err(format!("line {} is out of range or cached twice", e.line));
            }
            if e.valid == 0 || e.freq > 3 || e.referenced & !e.valid != 0 {
                return Err(format!("line {} has an invalid entry", e.line));
            }
            let queue = match e.queue {
                QUEUE_SMALL => Queue::Small,
                QUEUE_MAIN => Queue::Main,
                q => return Err(format!("line {} is in unknown queue {q}", e.line)),
            };
            used[s] = true;
            let slot = &mut self.slots[s];
            *slot = Slot {
                line: e.line,
                valid: e.valid,
                referenced: e.referenced,
                epoch: 1,
                pins: 0,
                freq: e.freq,
                queue,
                pending: 0,
                pending_tag: 0,
            };
            if queue == Queue::Small {
                self.small.push_back((e.slot, 1));
                self.small_live += 1;
            } else {
                self.main.push_back((e.slot, 1));
                self.main_live += 1;
            }
            self.map.insert(e.line, e.slot);
        }
        self.free = (0..n as u32).rev().filter(|&s| !used[s as usize]).collect();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads a line as the engine would: allocate on a miss, fill all its
    /// blocks, and count the read.
    fn read(ix: &mut Index, line: u64) -> bool {
        match ix.lookup(line) {
            Some(s) => {
                ix.touch(s, u64::MAX);
                true
            }
            None => {
                let s = ix.allocate(line).expect("a slot");
                ix.pin(s);
                ix.add_valid(s, u64::MAX, u64::MAX);
                ix.unpin(s);
                false
            }
        }
    }

    #[test]
    fn scan_does_not_flush_hot_lines() {
        let mut ix = Index::new(100, 10, 1);
        // A hot set of 50 lines, read twice so they reach the main queue.
        for _ in 0..3 {
            for l in 0..50 {
                read(&mut ix, l);
            }
        }
        // A long one-time scan.
        for l in 1000..11_000 {
            read(&mut ix, l);
        }
        let hits = (0..50).filter(|&l| ix.lookup(l).is_some()).count();
        assert_eq!(hits, 50, "{:?}", ix.stats());
        // The hot lines sit in the main queue; the scan only cycles through
        // the small queue, which keeps whatever space the main queue doesn't
        // need.
        let st = ix.stats();
        assert_eq!((st.used, st.main, st.small), (100, 50, 50), "{st:?}");
        assert_eq!(st.evictions, 9_950);
    }

    #[test]
    fn ghost_hit_goes_to_main() {
        let mut ix = Index::new(10, 10, 1);
        for l in 0..10 {
            read(&mut ix, l);
        }
        read(&mut ix, 100); // evicts line 0 (oldest in small) into the ghost queue
        assert!(ix.lookup(0).is_none());
        read(&mut ix, 0);
        let s = ix.lookup(0).unwrap();
        assert_eq!(ix.slot(s).queue, Queue::Main);
        assert_eq!(ix.stats().ghost_hits, 1);
    }

    #[test]
    fn pinned_slots_are_never_evicted() {
        let mut ix = Index::new(4, 25, 1);
        let mut slots = vec![];
        for l in 0..4 {
            let s = ix.allocate(l).unwrap();
            ix.pin(s);
            ix.add_valid(s, 1, 0);
            slots.push(s);
        }
        assert!(ix.allocate(99).is_none());
        assert_eq!(ix.stats().alloc_failures, 1);
        ix.unpin(slots[2]);
        let s = ix.allocate(99).unwrap();
        assert_eq!(s, slots[2]);
        assert!(ix.lookup(2).is_none());
    }

    #[test]
    fn invalidating_every_block_frees_the_slot() {
        let mut ix = Index::new(4, 25, 1);
        read(&mut ix, 7);
        let s = ix.lookup(7).unwrap();
        ix.invalidate(7, 0b1111);
        assert_eq!(ix.slot(s).valid, !0b1111);
        ix.invalidate(7, u64::MAX);
        assert!(ix.lookup(7).is_none());
        assert_eq!(ix.stats().used, 0);
        // A pinned slot stays until unpinned.
        read(&mut ix, 8);
        let s = ix.lookup(8).unwrap();
        ix.pin(s);
        ix.invalidate(8, u64::MAX);
        assert!(ix.lookup(8).is_some());
        ix.unpin(s);
        assert!(ix.lookup(8).is_none());
    }

    #[test]
    fn pending_blocks_keep_a_slot_until_settled_or_invalidated() {
        let mut ix = Index::new(4, 25, 1);
        let s = ix.allocate(5).unwrap();
        ix.pin(s);
        assert_eq!(ix.add_pending(s, 0b0110, 100), AddPending::New);
        assert_eq!(ix.add_pending(s, 0b1000, 100), AddPending::Added);
        ix.unpin(s);
        // Pending blocks are not valid, but the slot stays.
        assert_eq!((ix.lookup(5), ix.slot(s).valid), (Some(s), 0));
        let ep = ix.slot(s).epoch;
        assert_eq!(ix.pending_of(s, ep, 5, 100), 0b1110);
        assert_eq!(ix.pending_of(s, ep, 5, 99), 0);
        // A write clears pending blocks as it clears valid ones.
        ix.invalidate(5, 0b0010);
        assert_eq!(ix.pending_of(s, ep, 5, 100), 0b1100);
        ix.settle_pending(s, 0b0100);
        assert_eq!((ix.slot(s).valid, ix.slot(s).pending), (0b0100, 0));
        // A newer batch replaces an older one's pending blocks; an older
        // batch's never replace a newer one's.
        ix.pin(s);
        assert_eq!(ix.add_pending(s, 0b1, 200), AddPending::New);
        assert_eq!(ix.add_pending(s, 0b10000, 300), AddPending::Replaced(0b1));
        assert_eq!(ix.add_pending(s, 0b100000, 250), AddPending::Refused);
        ix.unpin(s);
        // Dropping every pending block of a slot with nothing valid frees it.
        ix.invalidate(5, 0b0100);
        assert!(ix.lookup(5).is_some());
        ix.settle_pending(s, 0);
        assert!(ix.lookup(5).is_none());
    }

    #[test]
    fn stale_queue_entries_are_compacted() {
        let mut ix = Index::new(8, 25, 1);
        for i in 0..10_000u64 {
            read(&mut ix, i % 4);
            ix.invalidate(i % 4, u64::MAX);
        }
        assert!(ix.small.len() < 2_000, "{}", ix.small.len());
    }

    #[test]
    fn export_import_keeps_order_and_state() {
        let mut ix = Index::new(20, 10, 1);
        for l in 0..30 {
            read(&mut ix, l % 25);
        }
        read(&mut ix, 3);
        let saved = ix.export();
        assert_eq!(saved.len() as u64, ix.stats().used);
        let mut ix2 = Index::new(20, 10, 1);
        ix2.import(&saved, 1000).unwrap();
        assert_eq!(ix2.export(), saved);
        assert_eq!(ix2.stats().small, ix.stats().small);
        assert_eq!(ix2.stats().main, ix.stats().main);
        // Allocation continues from the free slots.
        let used = ix2.stats().used;
        let s = ix2.allocate(500).unwrap();
        assert!(saved.iter().all(|e| e.slot != s) || used == 20);

        let mut bad = saved.clone();
        bad[1].slot = bad[0].slot;
        assert!(Index::new(20, 10, 1).import(&bad, 1000).is_err());
        assert!(Index::new(20, 10, 1).import(&saved, 10).is_err());
    }
}
