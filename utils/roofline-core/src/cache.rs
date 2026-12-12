//! Shared-LLC model (write-back, write-allocate) used to derive modeled DRAM
//! traffic from architectural accesses.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryTraffic {
    pub bytes_load: u64,
    pub bytes_store: u64,
}

#[derive(Clone, Copy, Debug)]
struct CacheLine {
    tag: u64,
    last_used: u64,
    valid: bool,
    dirty: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct MruEntry {
    line_address: u64,
    index: u32,
    valid: bool,
}

pub struct CacheModel {
    line_size: u64,
    line_shift: u32,
    /// Set when the set count is a power of two (the common case), replacing
    /// the division/modulo in set-index/tag computation with shifts.
    set_shift: Option<u32>,
    capacity: u64,
    associativity: usize,
    set_count: usize,
    /// Flat `set_count * associativity` array; set `i` occupies
    /// `[i * associativity, (i + 1) * associativity)`. Unoccupied ways have
    /// `valid == false`. A flat layout keeps neighboring sets on the same cache
    /// lines of the host, which matters for streaming workloads.
    lines: Vec<CacheLine>,
    clock: u64,
    /// Small MRU filter over recently hit lines: `(line_address, flat index)`.
    /// Skips set lookup and tag scan for the few lines hot loops cycle through.
    /// Stored indexes stay valid as long as no line is replaced, so the whole
    /// filter is invalidated on every miss (misses are comparatively rare).
    mru: [MruEntry; MRU_WAYS],
    mru_cursor: usize,
}

const MRU_WAYS: usize = 4;

impl CacheModel {
    pub fn new(line_size: u64, capacity: u64, associativity: usize) -> Option<Self> {
        if !line_size.is_power_of_two() || line_size == 0 || associativity == 0 {
            return None;
        }
        let lines = capacity / line_size;
        let set_count = lines / associativity as u64;
        if set_count == 0 {
            return None;
        }
        let set_count_usize = usize::try_from(set_count).ok()?;
        let total_ways = set_count_usize.checked_mul(associativity)?;
        if total_ways > u32::MAX as usize {
            return None;
        }
        Some(Self {
            line_size,
            line_shift: line_size.trailing_zeros(),
            set_shift: set_count
                .is_power_of_two()
                .then(|| set_count.trailing_zeros()),
            capacity: set_count * associativity as u64 * line_size,
            associativity,
            set_count: set_count_usize,
            lines: vec![
                CacheLine {
                    tag: 0,
                    last_used: 0,
                    valid: false,
                    dirty: false,
                };
                total_ways
            ],
            clock: 0,
            mru: [MruEntry::default(); MRU_WAYS],
            mru_cursor: 0,
        })
    }

    pub fn line_size(&self) -> u64 {
        self.line_size
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn associativity(&self) -> usize {
        self.associativity
    }

    /// Inlined into the batch-processing loop: at billions of calls per run,
    /// call overhead alone is measurable.
    #[inline(always)]
    pub fn access(&mut self, address: u64, size: u64, store: bool) -> MemoryTraffic {
        let mut traffic = MemoryTraffic::default();
        if size == 0 {
            return traffic;
        }
        let first_line = address >> self.line_shift;
        if size == 1 {
            self.access_line(first_line, store, &mut traffic);
            return traffic;
        }
        let last_address = address.saturating_add(size - 1);
        let last_line = last_address >> self.line_shift;

        if first_line == last_line {
            self.access_line(first_line, store, &mut traffic);
        } else {
            for line_address in first_line..=last_line {
                self.access_line(line_address, store, &mut traffic);
            }
        }
        traffic
    }

    #[inline(always)]
    fn access_line(&mut self, line_address: u64, store: bool, traffic: &mut MemoryTraffic) {
        self.clock = self.clock.wrapping_add(1);
        for entry in &self.mru {
            if entry.valid && entry.line_address == line_address {
                let line = &mut self.lines[entry.index as usize];
                line.last_used = self.clock;
                if store {
                    line.dirty = true;
                }
                return;
            }
        }
        let (set_index, tag) = match self.set_shift {
            Some(shift) => (
                (line_address & ((1_u64 << shift) - 1)) as usize,
                line_address >> shift,
            ),
            None => (
                (line_address % self.set_count as u64) as usize,
                line_address / self.set_count as u64,
            ),
        };
        let base = set_index * self.associativity;
        let set = &mut self.lines[base..base + self.associativity];
        if let Some(way) = set.iter().position(|line| line.valid && line.tag == tag) {
            let line = &mut set[way];
            line.last_used = self.clock;
            if store {
                line.dirty = true;
            }
            self.mru[self.mru_cursor] = MruEntry {
                line_address,
                index: (base + way) as u32,
                valid: true,
            };
            self.mru_cursor = (self.mru_cursor + 1) % MRU_WAYS;
            return;
        }

        self.mru = [MruEntry::default(); MRU_WAYS];
        // Miss: fill an empty way or evict the least recently used one.
        let victim = set
            .iter()
            .enumerate()
            .find(|(_, line)| !line.valid)
            .map(|(way, _)| way)
            .unwrap_or_else(|| {
                set.iter()
                    .enumerate()
                    .min_by_key(|(_, line)| line.last_used)
                    .map(|(way, _)| way)
                    .unwrap_or(0)
            });
        if set[victim].valid && set[victim].dirty {
            traffic.bytes_store = traffic.bytes_store.saturating_add(self.line_size);
        }
        set[victim] = CacheLine {
            tag,
            last_used: self.clock,
            valid: true,
            dirty: store,
        };
        // A cold write uses ordinary write allocation. The instrumentation
        // layers do not currently expose enough instruction semantics to
        // identify every non-temporal store, so those are conservatively
        // modeled here.
        traffic.bytes_load = traffic.bytes_load.saturating_add(self.line_size);
    }

    pub fn flush(&mut self) -> MemoryTraffic {
        self.mru = [MruEntry::default(); MRU_WAYS];
        let mut dirty = 0_u64;
        for line in &mut self.lines {
            if line.valid && line.dirty {
                dirty += 1;
            }
            line.tag = 0;
            line.last_used = 0;
            line.valid = false;
            line.dirty = false;
        }
        MemoryTraffic {
            bytes_load: 0,
            bytes_store: dirty.saturating_mul(self.line_size),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_model_counts_write_allocate_dirty_eviction_and_final_flush() {
        let mut cache = CacheModel::new(64, 128, 1).unwrap();
        assert_eq!(
            cache.access(0, 8, false),
            MemoryTraffic {
                bytes_load: 64,
                bytes_store: 0
            }
        );
        assert_eq!(cache.access(8, 8, false), MemoryTraffic::default());
        assert_eq!(cache.access(8, 8, true), MemoryTraffic::default());
        assert_eq!(cache.access(16, 8, true), MemoryTraffic::default());
        assert_eq!(
            cache.access(128, 8, false),
            MemoryTraffic {
                bytes_load: 64,
                bytes_store: 64
            }
        );
        assert_eq!(cache.access(0, 8, false).bytes_load, 64);
        assert_eq!(cache.flush(), MemoryTraffic::default());
    }

    #[test]
    fn cache_model_splits_cross_line_accesses() {
        let mut cache = CacheModel::new(64, 256, 1).unwrap();
        assert_eq!(cache.access(60, 8, false).bytes_load, 128);
        assert!(CacheModel::new(48, 256, 1).is_none());
        assert!(CacheModel::new(64, 64, 2).is_none());
    }

    #[test]
    fn u64_max_address_does_not_collide_with_invalid_sentinels() {
        let mut cache = CacheModel::new(1, 1, 1).unwrap();
        assert_eq!(
            cache.access(u64::MAX, 1, true),
            MemoryTraffic {
                bytes_load: 1,
                bytes_store: 0,
            }
        );
        assert_eq!(cache.access(u64::MAX, 1, false), MemoryTraffic::default());
        assert_eq!(
            cache.flush(),
            MemoryTraffic {
                bytes_load: 0,
                bytes_store: 1,
            }
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    struct ReferenceLru {
        line_size: u64,
        line_shift: u32,
        set_count: usize,
        associativity: usize,
        lines: Vec<CacheLine>,
        clock: u64,
    }

    impl ReferenceLru {
        fn new(line_size: u64, set_count: usize, associativity: usize) -> Self {
            Self {
                line_size,
                line_shift: line_size.trailing_zeros(),
                set_count,
                associativity,
                lines: vec![
                    CacheLine {
                        tag: 0,
                        last_used: 0,
                        valid: false,
                        dirty: false,
                    };
                    set_count * associativity
                ],
                clock: 0,
            }
        }

        fn access(&mut self, address: u64, size: u64, store: bool) -> MemoryTraffic {
            let mut traffic = MemoryTraffic::default();
            if size == 0 {
                return traffic;
            }
            let first = address >> self.line_shift;
            if size == 1 {
                self.access_line(first, store, &mut traffic);
                return traffic;
            }
            let last = address.saturating_add(size - 1) >> self.line_shift;
            if first == last {
                self.access_line(first, store, &mut traffic);
            } else {
                for line_address in first..=last {
                    self.access_line(line_address, store, &mut traffic);
                }
            }
            traffic
        }

        fn access_line(&mut self, line_address: u64, store: bool, traffic: &mut MemoryTraffic) {
            self.clock = self.clock.wrapping_add(1);
            let set_shift = self.set_count.trailing_zeros();
            let set_index = (line_address & ((1_u64 << set_shift) - 1)) as usize;
            let tag = line_address >> set_shift;
            let base = set_index * self.associativity;
            let set = &mut self.lines[base..base + self.associativity];
            if let Some(way) = set.iter().position(|line| line.valid && line.tag == tag) {
                set[way].last_used = self.clock;
                if store {
                    set[way].dirty = true;
                }
                return;
            }
            let victim = set
                .iter()
                .enumerate()
                .find(|(_, line)| !line.valid)
                .map(|(w, _)| w)
                .unwrap_or_else(|| {
                    set.iter()
                        .enumerate()
                        .min_by_key(|(_, line)| line.last_used)
                        .map(|(w, _)| w)
                        .unwrap_or(0)
                });
            if set[victim].valid && set[victim].dirty {
                traffic.bytes_store = traffic.bytes_store.saturating_add(self.line_size);
            }
            set[victim] = CacheLine {
                tag,
                last_used: self.clock,
                valid: true,
                dirty: store,
            };
            traffic.bytes_load = traffic.bytes_load.saturating_add(self.line_size);
        }

        fn flush(&mut self) -> MemoryTraffic {
            let mut dirty = 0_u64;
            for line in &mut self.lines {
                if line.valid && line.dirty {
                    dirty += 1;
                }
                line.valid = false;
                line.dirty = false;
                line.last_used = 0;
                line.tag = 0;
            }
            MemoryTraffic {
                bytes_load: 0,
                bytes_store: dirty.saturating_mul(self.line_size),
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_cache_single_byte_line_no_sentinel_collision() {
        let mut model = CacheModel::new(1, 1, 1).unwrap();
        let mut reference = ReferenceLru::new(1, 1, 1);

        let mut total_loads = 0_u64;
        let mut total_stores = 0_u64;

        // Full unrestricted u64 addresses including u64::MAX must never collide
        // with empty-line or invalid-MRU state.
        for _ in 0..2 {
            let address: u64 = kani::any();
            let store: bool = kani::any();

            let actual = model.access(address, 1, store);
            let expected = reference.access(address, 1, store);
            assert_eq!(actual, expected);

            total_loads = total_loads.saturating_add(actual.bytes_load);
            total_stores = total_stores.saturating_add(actual.bytes_store);
        }

        let flush_actual = model.flush();
        let flush_expected = reference.flush();
        assert_eq!(flush_actual, flush_expected);
        total_stores = total_stores.saturating_add(flush_actual.bytes_store);
        assert!(total_stores <= total_loads);
        assert_eq!(model.flush(), MemoryTraffic::default());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn verify_cache_mru_lru_equivalence_and_flush_conservation() {
        let line_size = 64_u64;
        let set_count = 1_usize;
        let associativity = 2_usize;
        let capacity = line_size * (set_count as u64) * (associativity as u64);

        let mut model = CacheModel::new(line_size, capacity, associativity).unwrap();
        let mut reference = ReferenceLru::new(line_size, set_count, associativity);

        let mut total_loads = 0_u64;
        let mut total_stores = 0_u64;

        // 3 distinct lines competing for a 2-way set over 3 accesses exercises
        // cold miss, set hit -> MRU insert, MRU hit, dirty promotion, LRU
        // eviction, dirty writeback, and MRU invalidation on miss.
        for _ in 0..3 {
            let line_idx: u64 = kani::any();
            kani::assume(line_idx < 3);
            let address = line_idx << 6;
            let store: bool = kani::any();

            let actual = model.access(address, 1, store);
            let expected = reference.access(address, 1, store);
            assert_eq!(actual, expected);

            total_loads = total_loads.saturating_add(actual.bytes_load);
            total_stores = total_stores.saturating_add(actual.bytes_store);
        }

        let flush_actual = model.flush();
        let flush_expected = reference.flush();
        assert_eq!(flush_actual, flush_expected);
        total_stores = total_stores.saturating_add(flush_actual.bytes_store);

        // Every dirty writeback must have been brought into cache via a prior load.
        assert!(total_stores <= total_loads);
        // A second flush on an empty cache emits zero traffic.
        assert_eq!(model.flush(), MemoryTraffic::default());
    }
}
