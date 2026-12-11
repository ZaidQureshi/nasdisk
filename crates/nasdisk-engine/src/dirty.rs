//! The dirty map: for every range of the virtual disk whose newest data is
//! not yet verified on the NAS, where that data lives in the write log (or
//! that a TRIM made it read as zeros). Also a plain set of ranges.

use std::collections::{BTreeMap, BTreeSet};

/// Where a dirty range's data is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Src {
    /// In the log; `pos` is the log position of the range's first byte.
    Log { pos: u64 },
    /// Trimmed: reads as zeros.
    Zero,
}

impl Src {
    fn advance(self, by: u64) -> Src {
        match self {
            Src::Log { pos } => Src::Log { pos: pos + by },
            Src::Zero => Src::Zero,
        }
    }
}

/// A dirty range `[start, end)` and the record (`lsn`) that wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Extent {
    pub start: u64,
    pub end: u64,
    pub lsn: u64,
    pub src: Src,
}

#[derive(Clone, Copy, Debug)]
struct Val {
    end: u64,
    lsn: u64,
    src: Src,
}

/// Non-overlapping dirty extents, with an index by record so that verified
/// records can be dropped without a full scan.
#[derive(Default)]
pub(crate) struct DirtyMap {
    map: BTreeMap<u64, Val>,
    by_lsn: BTreeSet<(u64, u64)>,
    bytes: u64,
}

impl DirtyMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of extents.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Bytes covered.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    fn add(&mut self, start: u64, end: u64, lsn: u64, src: Src) {
        debug_assert!(start < end);
        self.map.insert(start, Val { end, lsn, src });
        self.by_lsn.insert((lsn, start));
        self.bytes += end - start;
    }

    fn take(&mut self, start: u64) -> Val {
        let v = self.map.remove(&start).expect("dirty extent");
        self.by_lsn.remove(&(v.lsn, start));
        self.bytes -= v.end - start;
        v
    }

    /// Keys of the extents overlapping `[start, end)`, in order.
    fn overlapping_keys(&self, start: u64, end: u64) -> Vec<u64> {
        let mut keys = Vec::new();
        if let Some((&k, v)) = self.map.range(..start).next_back() {
            if v.end > start {
                keys.push(k);
            }
        }
        keys.extend(self.map.range(start..end).map(|(&k, _)| k));
        keys
    }

    /// Records that the newest data of `[start, end)` is `src`, written by
    /// the record at `lsn`. Parts already mapped to a later record keep
    /// their mapping, so writes that complete out of order end up ordered by
    /// their position in the log.
    pub fn insert(&mut self, start: u64, end: u64, lsn: u64, src: Src) {
        if start >= end {
            return;
        }
        let mut free = Vec::new(); // parts of the new range not held by newer extents
        let mut cursor = start;
        for k in self.overlapping_keys(start, end) {
            let v = self.map[&k];
            if v.lsn > lsn {
                if k > cursor {
                    free.push((cursor, k.min(end)));
                }
                cursor = cursor.max(v.end);
                continue;
            }
            let v = self.take(k);
            if k < start {
                self.add(k, start, v.lsn, v.src);
            }
            if v.end > end {
                self.add(end, v.end, v.lsn, v.src.advance(end - k));
            }
        }
        if cursor < end {
            free.push((cursor, end));
        }
        for (s, e) in free {
            self.add(s, e, lsn, src.advance(s - start));
        }
    }

    /// The extents overlapping `[start, end)`, clipped to it, in order.
    pub fn overlapping(&self, start: u64, end: u64) -> Vec<Extent> {
        self.overlapping_keys(start, end)
            .into_iter()
            .map(|k| {
                let v = self.map[&k];
                let s = k.max(start);
                Extent { start: s, end: v.end.min(end), lsn: v.lsn, src: v.src.advance(s - k) }
            })
            .collect()
    }

    /// Drops the extents written by records before `lsn`; returns the bytes
    /// they covered.
    pub fn remove_before(&mut self, lsn: u64) -> u64 {
        let keys: Vec<u64> = self.by_lsn.range(..(lsn, 0)).map(|&(_, s)| s).collect();
        let before = self.bytes;
        for k in keys {
            self.take(k);
        }
        before - self.bytes
    }

    /// All extents in order (for tests and merging batches).
    pub fn extents(&self) -> impl Iterator<Item = Extent> + '_ {
        self.map.iter().map(|(&start, v)| Extent { start, end: v.end, lsn: v.lsn, src: v.src })
    }
}

/// A set of byte ranges, merged where they touch.
#[derive(Default, Debug)]
pub(crate) struct RangeSet {
    map: BTreeMap<u64, u64>,
}

impl RangeSet {
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    pub fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        if let Some((&k, &v)) = self.map.range(..=start).next_back() {
            if v >= start {
                start = k;
                end = end.max(v);
                self.map.remove(&k);
            }
        }
        let inside: Vec<(u64, u64)> = self.map.range(start..=end).map(|(&k, &v)| (k, v)).collect();
        for (k, v) in inside {
            end = end.max(v);
            self.map.remove(&k);
        }
        self.map.insert(start, end);
    }

    pub fn overlaps(&self, start: u64, end: u64) -> bool {
        if start >= end {
            return false;
        }
        if let Some((_, &v)) = self.map.range(..=start).next_back() {
            if v > start {
                return true;
            }
        }
        self.map.range(start..end).next().is_some()
    }

    #[cfg(test)]
    fn ranges(&self) -> Vec<(u64, u64)> {
        self.map.iter().map(|(&k, &v)| (k, v)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(pos: u64) -> Src {
        Src::Log { pos }
    }

    fn check(m: &DirtyMap) {
        let mut prev_end = 0;
        let mut bytes = 0;
        for e in m.extents() {
            assert!(e.start < e.end && e.start >= prev_end, "{:?}", m.extents().collect::<Vec<_>>());
            assert!(m.by_lsn.contains(&(e.lsn, e.start)));
            prev_end = e.end;
            bytes += e.end - e.start;
        }
        assert_eq!(bytes, m.bytes);
        assert_eq!(m.by_lsn.len(), m.map.len());
    }

    #[test]
    fn later_writes_override_and_split() {
        let mut m = DirtyMap::new();
        m.insert(0, 100, 10, log(1000));
        m.insert(40, 60, 20, log(5000));
        check(&m);
        let ext: Vec<_> = m.extents().map(|e| (e.start, e.end, e.lsn, e.src)).collect();
        assert_eq!(ext, vec![(0, 40, 10, log(1000)), (40, 60, 20, log(5000)), (60, 100, 10, log(1060))]);
        // A trim over the middle and part of the right.
        m.insert(50, 80, 30, Src::Zero);
        check(&m);
        let ext: Vec<_> = m.extents().map(|e| (e.start, e.end, e.lsn, e.src)).collect();
        assert_eq!(
            ext,
            vec![(0, 40, 10, log(1000)), (40, 50, 20, log(5000)), (50, 80, 30, Src::Zero), (80, 100, 10, log(1080))]
        );
        assert_eq!(m.bytes(), 100);
    }

    #[test]
    fn an_older_write_completing_late_keeps_out_of_newer_parts() {
        let mut m = DirtyMap::new();
        m.insert(20, 30, 50, log(9000)); // newer, completed first
        m.insert(60, 70, 60, log(9500));
        m.insert(0, 100, 40, log(1000)); // older, completed last
        check(&m);
        let ext: Vec<_> = m.extents().map(|e| (e.start, e.end, e.lsn, e.src)).collect();
        assert_eq!(
            ext,
            vec![
                (0, 20, 40, log(1000)),
                (20, 30, 50, log(9000)),
                (30, 60, 40, log(1030)),
                (60, 70, 60, log(9500)),
                (70, 100, 40, log(1070)),
            ]
        );
    }

    #[test]
    fn overlapping_clips_and_remove_before_drops_old_records() {
        let mut m = DirtyMap::new();
        m.insert(0, 100, 10, log(1000));
        m.insert(200, 300, 20, Src::Zero);
        m.insert(300, 400, 30, log(7000));
        let o = m.overlapping(50, 350);
        assert_eq!(
            o,
            vec![
                Extent { start: 50, end: 100, lsn: 10, src: log(1050) },
                Extent { start: 200, end: 300, lsn: 20, src: Src::Zero },
                Extent { start: 300, end: 350, lsn: 30, src: log(7000) },
            ]
        );
        assert!(m.overlapping(100, 200).is_empty());
        assert_eq!(m.remove_before(30), 200);
        check(&m);
        assert_eq!(m.extents().map(|e| e.start).collect::<Vec<_>>(), vec![300]);
        assert_eq!(m.remove_before(31), 100);
        assert_eq!(m.len(), 0);
    }

    #[test]
    fn random_inserts_match_a_model() {
        let mut m = DirtyMap::new();
        let mut model = vec![None::<(u64, Src)>; 2048];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for i in 0..3000u64 {
            let s = rnd(2000);
            let e = (s + 1 + rnd(100)).min(2048);
            // Mostly increasing LSNs, sometimes an older one arriving late.
            let lsn = if rnd(5) == 0 { i.saturating_sub(rnd(20)) * 10 + 1 } else { i * 10 + 5 };
            let src = if rnd(4) == 0 { Src::Zero } else { log(lsn * 4096) };
            m.insert(s, e, lsn, src);
            for b in s..e {
                if model[b as usize].map_or(true, |(l, _)| l <= lsn) {
                    model[b as usize] = Some((lsn, src.advance(b - s)));
                }
            }
            if i % 500 == 499 {
                let cut = i * 10 - 2000;
                m.remove_before(cut);
                for v in model.iter_mut() {
                    if v.is_some_and(|(l, _)| l < cut) {
                        *v = None;
                    }
                }
            }
        }
        check(&m);
        let mut got = vec![None; 2048];
        for e in m.extents() {
            for b in e.start..e.end {
                got[b as usize] = Some((e.lsn, e.src.advance(b - e.start)));
            }
        }
        assert_eq!(got, model);
    }

    #[test]
    fn range_set() {
        let mut r = RangeSet::default();
        r.insert(10, 20);
        r.insert(30, 40);
        r.insert(20, 25); // touches: merged
        assert_eq!(r.ranges(), vec![(10, 25), (30, 40)]);
        assert!(r.overlaps(24, 26));
        assert!(!r.overlaps(25, 30));
        assert!(r.overlaps(0, 11));
        assert!(!r.overlaps(40, 50));
        r.insert(5, 35);
        assert_eq!(r.ranges(), vec![(5, 40)]);
        r.insert(100, 200);
        assert_eq!(r.ranges(), vec![(5, 40), (100, 200)]);
        r.clear();
        assert!(r.is_empty());
    }
}
